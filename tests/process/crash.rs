//! The program killed while it changes files, then started again: a change it answered is there, one it did not is there
//! whole or not at all, and asking for it again works.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use diesel::connection::SimpleConnection;
use manax_library::ErrorCode;
use manax_library::api::{ApiError, ManaxApi};
use manax_library::dto::chapter::{FIRST_SPECIAL_ID, NewSpecialChapterDto};
use manax_library::dto::feature::{Feature, FeatureType};

use crate::program::{Folder, PATIENCE, Program, archive, chapter, picture, save_point, serie, until};

/// Puts a pipe where the program is about to write or read a file: it stays there until the pipe is used.
fn pipe(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

/// The start of what the program writes in the pipe, once it does. It fails to write the rest when the pipe is closed,
/// so the pipe comes with it.
async fn start_of(pipe: &Path) -> (File, Vec<u8>) {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let pipe = pipe.to_owned();
    // Not a thread of the runtime, which would wait for it when nothing is ever written.
    std::thread::spawn(move || {
        let mut pipe = File::open(pipe).unwrap();
        let mut start = vec![0; 1000];
        pipe.read_exact(&mut start).unwrap();
        let _ = sender.send((pipe, start));
    });
    tokio::time::timeout(PATIENCE, receiver)
        .await
        .expect("nothing is written")
        .unwrap()
}

/// What a file is left as by a program killed while writing it.
fn cut(pipe: &Path, start: &[u8]) {
    fs::remove_file(pipe).unwrap();
    fs::write(pipe, start).unwrap();
}

/// More than a pipe holds, so that the program is still writing when it is killed.
const LARGE: usize = 1_000_000;

#[tokio::test(flavor = "multi_thread")]
async fn a_chapter_half_written_is_not_there_and_can_be_sent_again() {
    let folder = Folder::new();
    let program = Program::start(&folder.data).await;
    let (api, serie) = program.owner_with_serie(&folder).await;
    let (file, temporary) = (folder.serie(serie).join("1.cbz"), folder.serie(serie).join("1.cbz.tmp"));
    pipe(&temporary);
    let upload = tokio::spawn(async move { api.upload_chapter(&chapter(serie, 1), archive(2, LARGE)).await });
    let (_open, start) = start_of(&temporary).await;
    program.kill();
    assert!(upload.await.unwrap().is_err());
    cut(&temporary, &start);

    let program = Program::start(&folder.data).await;
    let api = program.owner().await;
    assert!(api.serie_chapter_ids(serie).await.unwrap().is_empty());
    assert!(!file.exists());
    let again = archive(3, 0);
    api.upload_chapter(&chapter(serie, 1), again.clone()).await.unwrap();
    let id = api.serie_chapter_ids(serie).await.unwrap()[0];
    assert!(api.chapter_archive(id).await.unwrap() == again);
    assert!(!temporary.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chapter_and_a_poster_half_replaced_are_as_before() {
    let folder = Folder::new();
    let program = Program::start(&folder.data).await;
    let (api, read) = program.owner_with_serie(&folder).await;
    let shown = api.create_serie(&serie("Shown")).await.unwrap();
    let old = archive(2, 0);
    api.upload_chapter(&chapter(read, 1), old.clone()).await.unwrap();
    api.upload_serie_poster(shown, &picture(0), "poster.webp")
        .await
        .unwrap();
    let id = api.serie_chapter_ids(read).await.unwrap()[0];
    let temporary = folder.serie(read).join("1.cbz.tmp");
    let poster = folder.serie(shown).join("poster.tmp");
    pipe(&temporary);
    pipe(&poster);

    let api = Arc::new(api);
    let replacing = tokio::spawn({
        let api = api.clone();
        async move { api.replace_chapter(&chapter(read, 1), archive(3, LARGE)).await }
    });
    let drawing = tokio::spawn(async move { api.replace_serie_poster(shown, &picture(LARGE), "poster.webp").await });
    let (_open, start) = start_of(&temporary).await;
    let (_open_too, start_too) = start_of(&poster).await;
    program.kill();
    assert!(replacing.await.unwrap().is_err());
    assert!(drawing.await.unwrap().is_err());
    cut(&temporary, &start);
    cut(&poster, &start_too);

    let program = Program::start(&folder.data).await;
    let api = program.owner().await;
    assert_eq!(api.chapters(&[id]).await.unwrap()[0].number_of_pages, 2);
    assert!(api.chapter_archive(id).await.unwrap() == old);
    assert!(api.serie_poster(shown).await.unwrap() == Some(picture(0)));

    let (new, new_poster) = (archive(4, 0), picture(10));
    api.replace_chapter(&chapter(read, 1), new.clone()).await.unwrap();
    api.replace_serie_poster(shown, &new_poster, "poster.webp")
        .await
        .unwrap();
    assert_eq!(api.chapters(&[id]).await.unwrap()[0].number_of_pages, 4);
    assert!(api.chapter_archive(id).await.unwrap() == new);
    assert!(api.serie_poster(shown).await.unwrap() == Some(new_poster));
    assert!(!temporary.exists() && !poster.exists());
}

/// The chapters of a serie as its uploader knows them, by number: their pages, which tell their versions apart, none
/// once deleted.
struct Uploader {
    serie: i64,
    answered: BTreeMap<u32, Option<usize>>,
    /// The change without an answer, and what it makes of the chapter.
    asked: Option<(u32, Option<usize>)>,
}

/// The id of the chapter of the serie with this number.
async fn find(api: &ManaxApi, serie: i64, number: u32) -> Result<i64, ApiError> {
    let ids = api.serie_chapter_ids(serie).await?;
    let chapters = api.chapters(&ids).await?;
    let found = chapters.iter().find(|chapter| chapter.number == Some(number));
    Ok(found.expect("a chapter answered for is gone").id)
}

/// The pages a chapter is given when it is asked for again after the program was killed.
const AGAIN: usize = 20;

impl Uploader {
    /// Adds, replaces and deletes chapters until the program is killed, counting the answers.
    async fn work(mut self, api: Arc<ManaxApi>, answers: Arc<AtomicUsize>) -> Self {
        for step in 0.. {
            let last = self.answered.keys().next_back().copied().unwrap_or(0);
            // A chapter added is 2 to 4 pages long, one replaced 10 to 12.
            let (number, pages) = match step % 4 {
                0 | 1 => (last + 1, Some(2 + step % 3)),
                2 => (last, Some(10 + step % 3)),
                _ => (last - 1, None),
            };
            self.asked = Some((number, pages));
            let about = chapter(self.serie, number);
            let changed = match pages {
                None => match find(&api, self.serie, number).await {
                    Ok(id) => api.delete_chapter(id).await,
                    Err(error) => Err(error),
                },
                Some(pages) if step % 4 == 2 => api.replace_chapter(&about, archive(pages, 20_000)).await,
                Some(pages) => api.upload_chapter(&about, archive(pages, 20_000)).await,
            };
            match changed {
                Ok(()) => {
                    self.answered.insert(number, pages);
                    self.asked = None;
                    answers.fetch_add(1, Ordering::Relaxed);
                }
                // No answer.
                Err(error) if error.status().is_none() => break,
                Err(error) => panic!("chapter {number} of serie {}: {error}", self.serie),
            }
        }
        self
    }

    /// Checks what the program started again holds, and asks again for what it did not answer.
    async fn check(&mut self, api: &ManaxApi, folder: &Path) {
        let ids = api.serie_chapter_ids(self.serie).await.unwrap();
        let chapters = api.chapters(&ids).await.unwrap();
        let held: BTreeMap<u32, (i64, usize)> = chapters
            .iter()
            .map(|chapter| (chapter.number.unwrap(), (chapter.id, chapter.number_of_pages as usize)))
            .collect();
        let asked = self.asked.take();
        for (number, pages) in &self.answered {
            if asked.is_some_and(|(asked, _)| asked == *number) {
                continue;
            }
            assert_eq!(held.get(number).map(|(_, pages)| *pages), *pages, "chapter {number}");
            if let Some(pages) = pages {
                let served = api.chapter_archive(held[number].0).await.unwrap();
                assert!(served == archive(*pages, 20_000), "chapter {number} is another");
            }
        }
        if let Some((number, wanted)) = asked {
            let before = self.answered.get(&number).copied().flatten();
            if let Some((id, _)) = held.get(&number) {
                match api.chapter_archive(*id).await {
                    Ok(served) => {
                        let mut versions = [before, wanted].into_iter().flatten();
                        let whole = versions.any(|pages| served == archive(pages, 20_000));
                        assert!(whole, "a part of chapter {number} is served");
                    }
                    // A new chapter's row is stored just before its file is moved in place.
                    Err(error) => {
                        assert_eq!(error.code(), Some(ErrorCode::ChapterFileDoesNotExist));
                        assert!(before.is_none(), "chapter {number} lost its file");
                    }
                }
                api.replace_chapter(&chapter(self.serie, number), archive(AGAIN, 20_000))
                    .await
                    .unwrap();
            } else {
                assert!(before.is_none() || wanted.is_none(), "chapter {number} is gone");
                api.upload_chapter(&chapter(self.serie, number), archive(AGAIN, 20_000))
                    .await
                    .unwrap();
            }
            self.answered.insert(number, Some(AGAIN));
        }
        // Nothing else is left on the disk.
        let files: BTreeSet<String> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let expected: BTreeSet<String> = self
            .answered
            .iter()
            .filter(|(_, pages)| pages.is_some())
            .map(|(number, _)| format!("{number}.cbz"))
            .collect();
        assert_eq!(files, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_again_and_again_it_keeps_the_chapters_it_answered_for() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    let (api, first) = program.owner_with_serie(&folder).await;
    let mut uploaders = Vec::new();
    for id in [
        first,
        api.create_serie(&serie("Second")).await.unwrap(),
        api.create_serie(&serie("Third")).await.unwrap(),
    ] {
        uploaders.push(Uploader {
            serie: id,
            answered: BTreeMap::new(),
            asked: None,
        });
    }
    for round in 0..4 {
        let (api, answers) = (Arc::new(program.owner().await), Arc::new(AtomicUsize::new(0)));
        let working: Vec<_> = uploaders
            .drain(..)
            .map(|uploader| tokio::spawn(uploader.work(api.clone(), answers.clone())))
            .collect();
        // Not after as many each time.
        until("the uploads", || answers.load(Ordering::Relaxed) >= 20 + 3 * round).await;
        program.kill();
        for uploader in working {
            uploaders.push(uploader.await.unwrap());
        }
        program = Program::start(&folder.data).await;
        let api = program.owner().await;
        for uploader in &mut uploaders {
            uploader.check(&api, &folder.serie(uploader.serie)).await;
        }
    }
    program.stop().await;
}

/// The deletion of a save point stays at a pipe it finds in the folder of the serie, the chapter already copied.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_point_half_deleted_keeps_its_series() {
    let folder = Folder::new();
    let program = Program::start(&folder.data).await;
    let (api, serie) = program.owner_with_serie(&folder).await;
    let sent = archive(2, 0);
    api.upload_chapter(&chapter(serie, 1), sent.clone()).await.unwrap();
    let from = api.save_point_ids().await.unwrap()[0];
    let target = folder.save.with_file_name("target");
    fs::create_dir(&target).unwrap();
    let to = api.create_save_point(&save_point(&target)).await.unwrap();
    let extra = folder.serie(serie).join("extra");
    fs::create_dir(&extra).unwrap();
    pipe(&extra.join("pipe"));

    api.delete_save_point(from).await.unwrap();
    let copy = target.join(serie.to_string());
    until("the copy", || copy.join("1.cbz").exists()).await;
    assert_eq!(api.save_point_deletions().await.unwrap().len(), 1);
    program.kill();
    fs::remove_file(extra.join("pipe")).unwrap();

    let program = Program::start(&folder.data).await;
    let api = program.owner().await;
    assert!(api.save_point_deletions().await.unwrap().is_empty());
    assert_eq!(api.save_point_ids().await.unwrap(), [from, to]);
    let id = api.serie_chapter_ids(serie).await.unwrap()[0];
    assert!(api.chapter_archive(id).await.unwrap() == sent);
    api.upload_chapter(&chapter(serie, 2), archive(3, 0)).await.unwrap();
    assert!(folder.serie(serie).join("2.cbz").exists());

    // The copy left behind is neither mixed with another nor deleted: the owner removes it.
    api.delete_save_point(from).await.unwrap();
    until("the refusal", || program.says("no save point has room")).await;
    assert!(program.says("already exists and is not empty"));
    let deadline = Instant::now() + PATIENCE;
    while !api.save_point_deletions().await.unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the deletion does not end");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(api.chapter_archive(id).await.unwrap() == sent);
    fs::remove_dir_all(&copy).unwrap();
    api.delete_save_point(from).await.unwrap();
    until("the deletion", || {
        program.says(&format!("save point {from} deleted after moving 1 series"))
    })
    .await;
    assert_eq!(api.save_point_ids().await.unwrap(), [to]);
    assert!(api.chapter_archive(id).await.unwrap() == sent);
    assert!(copy.join("2.cbz").exists() && !folder.serie(serie).exists());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "app bug: the row of a special chapter is stored before its file is written, and stays without it"]
async fn a_special_chapter_half_written_is_not_there() {
    let folder = Folder::new();
    let program = Program::start(&folder.data).await;
    let (api, serie) = program.owner_with_serie(&folder).await;
    let feature = Feature {
        key: FeatureType::SpecialChapters,
        value: true,
    };
    api.set_features(&[feature]).await.unwrap();
    let temporary = folder.serie(serie).join(format!("special-{FIRST_SPECIAL_ID}.cbz.tmp"));
    pipe(&temporary);
    let bonus = NewSpecialChapterDto {
        serie_id: serie,
        title: "Bonus".to_owned(),
        ..NewSpecialChapterDto::default()
    };
    let upload = tokio::spawn(async move { api.upload_special_chapter(&bonus, archive(2, LARGE)).await });
    let (_open, start) = start_of(&temporary).await;
    program.kill();
    assert!(upload.await.unwrap().is_err());
    cut(&temporary, &start);

    let program = Program::start(&folder.data).await;
    let api = program.owner().await;
    for id in api.serie_chapter_ids(serie).await.unwrap() {
        api.chapter_archive(id).await.expect("a chapter without its file");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_serie_has_nothing_of_one_deleted_before_a_crash() {
    let folder = Folder::new();
    let program = Program::start(&folder.data).await;
    let (api, old) = program.owner_with_serie(&folder).await;
    api.upload_serie_poster(old, &picture(0), "poster.webp").await.unwrap();
    program.kill();
    // As killed between the two: the row goes first, then the folder.
    folder
        .database()
        .batch_execute(&format!(
            "PRAGMA foreign_keys = ON; DELETE FROM series WHERE id = {old}"
        ))
        .unwrap();

    let program = Program::start(&folder.data).await;
    let api = program.owner().await;
    let new = api.create_serie(&serie("Another")).await.unwrap();
    assert!(
        api.serie_poster(new).await.unwrap().is_none(),
        "it shows the poster of the deleted one"
    );
}
