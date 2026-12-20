//! Turns the gettext catalogues of `locales/` (`<language>.po`) into a Rust table, `catalogues.rs` in `OUT_DIR`, which
//! `src/web/lang.rs` includes. English is the text of the templates and has no catalogue. Read: `msgid`,
//! `msgid_plural`, `msgstr`, `msgstr[n]`, continued strings and the `Plural-Forms` header. An entry left empty or
//! marked fuzzy is untranslated: the English text is shown.

use std::fmt::Write as _;
use std::path::Path;
use std::{env, fs};

struct Entry {
    id: String,
    forms: Vec<String>,
    fuzzy: bool,
}

fn main() {
    println!("cargo:rerun-if-changed=locales");
    println!("cargo:rerun-if-changed=build.rs");
    let mut files: Vec<_> = fs::read_dir("locales")
        .expect("locales/")
        .map(|file| file.expect("locales/").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "po"))
        .collect();
    files.sort();

    let mut output = String::from("pub static CATALOGUES: &[Catalogue] = &[\n");
    for path in files {
        let code = path
            .file_stem()
            .and_then(|name| name.to_str())
            .expect("a language code");
        let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let (rule, mut entries) = parse(&path, &text);
        entries.retain(|entry| !entry.fuzzy && entry.forms.iter().all(|form| !form.is_empty()));
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        for pair in entries.windows(2) {
            assert!(pair[0].id != pair[1].id, "{}: {:?} twice", path.display(), pair[0].id);
        }
        writeln!(
            output,
            "    Catalogue {{ code: {code:?}, plural: PluralRule::{rule}, entries: &["
        )
        .unwrap();
        for entry in entries {
            writeln!(output, "        ({:?}, &{:?}),", entry.id, entry.forms).unwrap();
        }
        output.push_str("    ] },\n");
    }
    output.push_str("];\n");
    let target = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("catalogues.rs");
    fs::write(target, output).expect("catalogues.rs");
}

/// The plural rule named by the header, and the entries.
fn parse(path: &Path, text: &str) -> (&'static str, Vec<Entry>) {
    let fail = |line: usize, what: &str| -> ! { panic!("{}:{line}: {what}", path.display()) };
    let mut entries: Vec<Entry> = Vec::new();
    let mut fuzzy = false;
    // Where a continued string goes: the id, or the form (by index) of the entry being read.
    let mut target: Option<Option<usize>> = None;
    for (index, line) in text.lines().enumerate() {
        let (number, line) = (index + 1, line.trim());
        if line.is_empty() {
            fuzzy = false;
            target = None;
        } else if let Some(flags) = line.strip_prefix("#,") {
            fuzzy = flags.split(',').any(|flag| flag.trim() == "fuzzy");
        } else if line.starts_with('#') {
        } else if line.starts_with("msgctxt") {
            fail(number, "msgctxt is not supported");
        } else if let Some(rest) = line.strip_prefix("msgid_plural") {
            if entries.is_empty() {
                fail(number, "msgid_plural before msgid");
            }
            let _ = unquote(rest, number, path);
            target = Some(None);
        } else if let Some(rest) = line.strip_prefix("msgid") {
            entries.push(Entry {
                id: unquote(rest, number, path),
                forms: Vec::new(),
                fuzzy,
            });
            target = Some(None);
        } else if let Some(rest) = line.strip_prefix("msgstr") {
            let Some(entry) = entries.last_mut() else {
                fail(number, "msgstr before msgid")
            };
            let (form, rest) = match rest.strip_prefix('[') {
                Some(rest) => {
                    let (form, rest) = rest.split_once(']').unwrap_or_else(|| fail(number, "unclosed ["));
                    (
                        form.parse::<usize>().unwrap_or_else(|_| fail(number, "plural form")),
                        rest,
                    )
                }
                None => (0, rest),
            };
            if form != entry.forms.len() {
                fail(number, "plural forms out of order");
            }
            entry.forms.push(unquote(rest, number, path));
            target = Some(Some(form));
        } else if line.starts_with('"') {
            let more = unquote(line, number, path);
            let Some(entry) = entries.last_mut() else {
                fail(number, "text before msgid")
            };
            match target {
                Some(Some(form)) => entry.forms[form].push_str(&more),
                Some(None) if entry.forms.is_empty() => entry.id.push_str(&more),
                _ => {}
            }
        } else {
            fail(number, "unknown line");
        }
    }
    let header = entries
        .iter()
        .position(|entry| entry.id.is_empty())
        .unwrap_or_else(|| fail(1, "no header entry"));
    let header = entries.remove(header);
    let forms = header.forms.first().map(String::as_str).unwrap_or_default();
    let rule = forms
        .lines()
        .find_map(|line| line.strip_prefix("Plural-Forms:"))
        .unwrap_or_else(|| fail(1, "no Plural-Forms header"))
        .replace([' ', '(', ')'], "");
    let rule = match rule.as_str() {
        "nplurals=1;plural=0;" => "Never",
        "nplurals=2;plural=n!=1;" => "NotOne",
        "nplurals=2;plural=n>1;" => "MoreThanOne",
        other => fail(1, &format!("unsupported Plural-Forms {other:?}")),
    };
    (rule, entries)
}

/// The text of a quoted string, escapes read.
fn unquote(text: &str, line: usize, path: &Path) -> String {
    let fail = |what: &str| -> ! { panic!("{}:{line}: {what}", path.display()) };
    let text = text.trim();
    let inner = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .unwrap_or_else(|| fail("a quoted string is expected"));
    let mut result = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        result.push(match chars.next() {
            Some('n') => '\n',
            Some('t') => '\t',
            Some('"') => '"',
            Some('\\') => '\\',
            _ => fail("unknown escape"),
        });
    }
    result
}
