//! `cargo bench --bench media`: checking uploads, reading archives and hashing passwords, where the server's CPU time
//! goes. Images are converted by the clients.

use std::hint::black_box;
use std::io::{Cursor, Write};
use std::path::Path;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use image::{DynamicImage, ImageFormat as Encoded, Rgb, RgbImage};
use manax_library::dto::setting::ImageFormat;
use manax_server::auth::password;
use manax_server::{files, images};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// A page of the default `max_chapter_width`, with gradients and grain so it weighs as much as a real one.
fn page() -> Vec<u8> {
    let (width, height) = (800, 1150);
    let picture = DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |x, y| {
        let grain = x.wrapping_mul(2_654_435_761).wrapping_add(y.wrapping_mul(40_503)) >> 27;
        let shade = ((x + y) * 223 / (width + height) + grain) as u8;
        Rgb([shade, shade.wrapping_add((y % 64) as u8), shade])
    }));
    let mut bytes = Cursor::new(Vec::new());
    picture.write_to(&mut bytes, Encoded::Jpeg).unwrap();
    bytes.into_inner()
}

fn cbz(pages: usize, page: &[u8]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for number in 0..pages {
        writer.start_file(format!("{number}.jpg"), stored).unwrap();
        writer.write_all(page).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn uploads(criterion: &mut Criterion) {
    let page = page();
    criterion.bench_function("upload/check an image", |bencher| {
        bencher.iter(|| images::check(black_box(&page), ImageFormat::Jpeg, Some(800)).unwrap())
    });
    let chapter = cbz(200, &page);
    criterion.bench_function("upload/check a chapter of 200 pages", |bencher| {
        bencher.iter(|| images::check_chapter(Cursor::new(black_box(&chapter)), ImageFormat::Jpeg, 800, 500).unwrap())
    });
}

fn archives(criterion: &mut Criterion) {
    let page = page();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("1.cbz");
    std::fs::write(&path, cbz(200, &page)).unwrap();

    criterion.bench_function("archive/page sizes of 200 pages", |bencher| {
        bencher.iter(|| files::page_sizes(black_box(Path::new(&path))).unwrap())
    });
    let indexes = files::PageIndexes::default();
    let no_headers = axum::http::HeaderMap::new();
    criterion.bench_function("archive/serve the last of 200 pages", |bencher| {
        bencher.iter(|| files::serve_page(black_box(&path), 199, &no_headers, &indexes).unwrap())
    });

    let names: Vec<String> = (0..500)
        .rev()
        .map(|number| format!("chapter 1/page {number:02}.jpg"))
        .collect();
    criterion.bench_function("archive/sort 500 page names", |bencher| {
        bencher.iter_batched(
            || names.clone(),
            |mut names| {
                names.sort_by(|a, b| files::natural_cmp(a, b));
                names
            },
            BatchSize::SmallInput,
        )
    });
}

/// Slow on purpose: these figures bound the sign-ins a second.
fn passwords(criterion: &mut Criterion) {
    let stored = password::hash("Correct-horse-1");
    let mut group = criterion.benchmark_group("password");
    group.sample_size(10);
    group.bench_function("verify", |bencher| {
        bencher.iter(|| password::verify(black_box("Correct-horse-1"), black_box(&stored)))
    });
    group.finish();
}

criterion_group!(benches, uploads, archives, passwords);
criterion_main!(benches);
