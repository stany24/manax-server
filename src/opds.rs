//! The Atom documents of the OPDS 1.2 catalog, with the page streaming extension (PSE) that lets a
//! reader fetch the pages of a chapter one by one instead of downloading its archive first.

use chrono::{DateTime, Utc};

pub const NAVIGATION_TYPE: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
pub const ACQUISITION_TYPE: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";
pub const OPEN_SEARCH_TYPE: &str = "application/opensearchdescription+xml";
pub const ARCHIVE_TYPE: &str = "application/x-cbz";

pub const ACQUISITION_REL: &str = "http://opds-spec.org/acquisition";
pub const IMAGE_REL: &str = "http://opds-spec.org/image";
pub const THUMBNAIL_REL: &str = "http://opds-spec.org/image/thumbnail";
pub const STREAM_REL: &str = "http://vaemendis.net/opds-pse/stream";

/// The scheme of the category giving the status of a serie: Ongoing, Completed, Hiatus or Cancelled.
pub const STATUS_SCHEME: &str = "urn:manax:status";

const ATOM: &str = "http://www.w3.org/2005/Atom";
const PSE: &str = "http://vaemendis.net/opds-pse/1.0";
/// The role of a person and the number of a chapter are no part of Atom: extensions that other readers skip.
const MANAX: &str = "urn:manax:opds";
const OPEN_SEARCH: &str = "http://a9.com/-/spec/opensearch/1.1/";

/// An element, named as written (with its prefix). Text and attribute values are cleaned and escaped on output.
#[derive(Debug, Clone)]
pub struct Element {
    name: &'static str,
    attributes: Vec<(&'static str, String)>,
    text: Option<String>,
    children: Vec<Element>,
}

impl Element {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            attributes: Vec::new(),
            text: None,
            children: Vec::new(),
        }
    }

    fn text(name: &'static str, text: impl Into<String>) -> Self {
        let mut element = Self::new(name);
        element.text = Some(text.into());
        element
    }

    fn attribute(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.attributes.push((name, value.into()));
        self
    }

    fn child(mut self, child: Element) -> Self {
        self.children.push(child);
        self
    }

    /// Adds children after the ones it has.
    pub fn children(mut self, children: impl IntoIterator<Item = Element>) -> Self {
        self.children.extend(children);
        self
    }

    fn write(&self, out: &mut String) {
        out.push('<');
        out.push_str(self.name);
        for (name, value) in &self.attributes {
            out.push(' ');
            out.push_str(name);
            out.push_str("=\"");
            escape(value, out);
            out.push('"');
        }
        if self.text.is_none() && self.children.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        if let Some(text) = &self.text {
            escape(text, out);
        }
        for child in &self.children {
            child.write(out);
        }
        out.push_str("</");
        out.push_str(self.name);
        out.push('>');
    }
}

/// Text as XML holds it: titles and descriptions are typed by users, and a control character would make the whole
/// document unreadable. Escaped for text and attribute values alike.
fn escape(text: &str, out: &mut String) {
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(character),
            // What XML 1.0 may not hold: control characters, and the non-characters U+FFFE and U+FFFF.
            c if c < ' ' || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            c => out.push(c),
        }
    }
}

fn timestamp(date: DateTime<Utc>) -> String {
    date.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn link(rel: &str, href: impl Into<String>, media_type: &str) -> Element {
    Element::new("link")
        .attribute("rel", rel)
        .attribute("href", href)
        .attribute("type", media_type)
}

/// The link to fetch the pages of a chapter one by one, `{pageNumber}` counting from 0.
pub fn stream_link(template: impl Into<String>, page_type: &str, page_count: u32) -> Element {
    link(STREAM_REL, template, page_type).attribute("pse:count", page_count.to_string())
}

pub fn entry(
    id: impl Into<String>,
    title: &str,
    updated: DateTime<Utc>,
    summary: Option<&str>,
    links: impl IntoIterator<Item = Element>,
) -> Element {
    let mut entry = Element::new("entry")
        .child(Element::text("id", id))
        .child(Element::text("title", title))
        .child(Element::text("updated", timestamp(updated)));
    if let Some(summary) = summary.filter(|summary| !summary.trim().is_empty()) {
        entry = entry.child(Element::text("summary", summary).attribute("type", "text"));
    }
    entry.children(links)
}

/// The role a person has, which Atom has no place for.
pub fn role(role: &str) -> Element {
    Element::text("manax:role", role)
}

/// Marks a special chapter, with the number of the chapter it comes after, empty before the first. Not in
/// `manax:number`: a reader would take it for that chapter.
pub fn special(after: Option<u32>) -> Element {
    Element::text(
        "manax:special",
        after.map(|after| after.to_string()).unwrap_or_default(),
    )
}

/// The number of a chapter, which Atom has no place for and its title may not say.
pub fn number(number: u32) -> Element {
    Element::text("manax:number", number.to_string())
}

/// When an entry first came to be, where `updated` is when it last changed.
pub fn published(date: DateTime<Utc>) -> Element {
    Element::text("published", timestamp(date))
}

/// A category of the feed: a tag, or with a scheme another kind of label, such as the status.
pub fn category(term: &str, scheme: Option<&str>) -> Element {
    let category = Element::new("category")
        .attribute("term", term)
        .attribute("label", term);
    match scheme {
        Some(scheme) => category.attribute("scheme", scheme),
        None => category,
    }
}

pub struct Feed<'a> {
    pub id: String,
    pub title: &'a str,
    pub updated: DateTime<Utc>,
    pub links: Vec<Element>,
    pub entries: Vec<Element>,
    /// What the feed is about, such as the description of a serie.
    pub subtitle: Option<&'a str>,
    /// Who made what the feed lists, each with the role they had, which readers that know no roles ignore; the catalog
    /// itself when there is none.
    pub authors: Vec<(String, Option<String>)>,
    /// Labels of what the feed lists, from [`category`].
    pub categories: Vec<Element>,
}

impl Feed<'_> {
    pub fn render(self) -> String {
        let mut feed = Element::new("feed")
            .attribute("xmlns", ATOM)
            .attribute("xmlns:pse", PSE)
            .attribute("xmlns:manax", MANAX)
            .child(Element::text("id", self.id))
            .child(Element::text("title", self.title))
            .child(Element::text("updated", timestamp(self.updated)));
        if let Some(subtitle) = self.subtitle.filter(|subtitle| !subtitle.trim().is_empty()) {
            feed = feed.child(Element::text("subtitle", subtitle).attribute("type", "text"));
        }
        let mut people: Vec<(String, Option<String>)> = self
            .authors
            .into_iter()
            .filter(|(name, _)| !name.trim().is_empty())
            .collect();
        if people.is_empty() {
            people.push(("Manax".to_owned(), None));
        }
        for (name, person_role) in people {
            let mut author = Element::new("author").child(Element::text("name", name));
            if let Some(person_role) = person_role.filter(|person_role| !person_role.trim().is_empty()) {
                author = author.child(role(&person_role));
            }
            feed = feed.child(author);
        }
        document(
            feed.children(self.categories)
                .children(self.links)
                .children(self.entries),
        )
    }
}

/// The description a reader fetches to learn how to search the catalog.
pub fn open_search_description(search_template: &str) -> String {
    document(
        Element::new("OpenSearchDescription")
            .attribute("xmlns", OPEN_SEARCH)
            .child(Element::text("ShortName", "Manax"))
            .child(Element::text("Description", "Search the series of Manax"))
            .child(Element::text("InputEncoding", "UTF-8"))
            .child(
                Element::new("Url")
                    .attribute("type", ACQUISITION_TYPE)
                    .attribute("template", search_template),
            ),
    )
}

fn document(root: Element) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    root.write(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn escaped(text: &str) -> String {
        let mut out = String::new();
        escape(text, &mut out);
        out
    }

    #[test]
    fn markup_is_text() {
        assert_eq!(escaped("<b>\"Q&A\"</b>"), "&lt;b&gt;&quot;Q&amp;A&quot;&lt;/b&gt;");
    }

    #[test]
    fn characters_xml_cannot_hold_are_dropped() {
        assert_eq!(escaped("a\u{0}b\u{8}c\u{b}d\u{c}e\u{fffe}f\u{ffff}g"), "abcdefg");
        assert_eq!(escaped("tab\tline\ncr\r"), "tab\tline\ncr\r");
        assert_eq!(escaped("😀 é"), "😀 é");
    }

    #[test]
    fn an_empty_element_is_self_closing() {
        let mut out = String::new();
        link("self", "/a", "text/plain").write(&mut out);
        assert_eq!(out, "<link rel=\"self\" href=\"/a\" type=\"text/plain\"/>");
    }

    #[test]
    fn a_feed_without_authors_is_the_catalogs() {
        let xml = Feed {
            id: "urn:x".into(),
            title: "T",
            updated: DateTime::from_timestamp(0, 0).unwrap(),
            links: vec![],
            entries: vec![],
            subtitle: None,
            authors: vec![(" ".into(), None)],
            categories: vec![],
        }
        .render();
        assert!(
            xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<feed xmlns=\"http://www.w3.org/2005/Atom\"")
        );
        assert!(xml.contains("<updated>1970-01-01T00:00:00Z</updated><author><name>Manax</name></author></feed>"));
    }
}
