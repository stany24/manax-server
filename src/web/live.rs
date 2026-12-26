//! What the events of the push channel change on the pages. A page says which [`Part`]s it shows; the topics it listens
//! to follow from them, and [`refresh`] tells the topic of every event there is. `live.js` is handed both, in `data-`
//! attributes, and decides nothing: a new event does not compile until it has its place here.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use manax_library::notification::NotificationType;
use serde::Serialize;

/// What an event is about, for the pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
enum Topic {
    Series,
    Images,
    Chapters,
    Volumes,
    Reads,
    Libraries,
    Tags,
    /// Persons and their roles.
    Persons,
    /// A person nothing credits yet, or the poster of one: on their own pages only.
    People,
    Ranks,
    /// No part of a page but the whole of it, and its navigation: it is loaded again.
    Page,
}

impl Topic {
    /// As [`Serialize`] writes it.
    fn name(self) -> &'static str {
        match self {
            Self::Series => "series",
            Self::Images => "images",
            Self::Chapters => "chapters",
            Self::Volumes => "volumes",
            Self::Reads => "reads",
            Self::Libraries => "libraries",
            Self::Tags => "tags",
            Self::Persons => "persons",
            Self::People => "people",
            Self::Ranks => "ranks",
            Self::Page => "page",
        }
    }
}

/// Where an event tells the one serie it is about; a page about another serie leaves it alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Serie {
    /// The payload is its id.
    Payload,
    /// The payload has a `serieId`.
    SerieId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct Refresh {
    topic: Topic,
    #[serde(skip_serializing_if = "Option::is_none")]
    serie: Option<Serie>,
}

/// What an event changes; nothing for one no page shows.
fn refresh(kind: NotificationType) -> Option<Refresh> {
    use NotificationType as T;
    let (topic, serie) = match kind {
        T::PermissionModified | T::FeatureModified => (Topic::Page, None),
        T::LibraryCreated | T::LibraryUpdated | T::LibraryDeleted => (Topic::Libraries, None),
        // The other series too: a page about one names those related to it.
        T::SerieCreated | T::SerieUpdated | T::SerieDeleted => (Topic::Series, None),
        T::PosterUpdated | T::BannerUpdated => (Topic::Images, Some(Serie::Payload)),
        T::RankCreated | T::RankUpdated | T::RankDeleted => (Topic::Ranks, None),
        T::ChapterAdded | T::ChapterUpdated => (Topic::Chapters, Some(Serie::SerieId)),
        // Its id only.
        T::ChapterRemoved => (Topic::Chapters, None),
        T::ReadCreated | T::ReadDeleted | T::ReadsChanged => (Topic::Reads, None),
        T::TagCreated | T::TagUpdated | T::TagDeleted => (Topic::Tags, None),
        T::PersonUpdated | T::PersonDeleted | T::PersonRoleUpdated | T::PersonRoleDeleted => (Topic::Persons, None),
        T::VolumeCreated | T::VolumeUpdated => (Topic::Volumes, Some(Serie::SerieId)),
        // Its id only.
        T::VolumeDeleted => (Topic::Volumes, None),
        // The pages of series show a person once a serie credits them, which is a change of the serie.
        T::PersonCreated | T::PersonPosterUpdated => (Topic::People, None),
        T::PersonRoleCreated => return None,
        // On no page.
        T::UserCreated
        | T::UserUpdated
        | T::UserDeleted
        | T::ReportedChapterIssueCreated
        | T::ReportedChapterIssueDeleted
        | T::ReportedSerieIssueCreated
        | T::ReportedSerieIssueDeleted
        | T::AutomaticChapterIssuesChanged
        | T::AutomaticSerieIssuesChanged
        | T::AgeRatingCreated
        | T::AgeRatingUpdated
        | T::AgeRatingDeleted
        | T::SavePointDeletionProgress
        | T::SavePointDeleted
        | T::SavePointDeletionFailed => return None,
        // The script's own: it refreshes after a reconnection.
        T::Connected => return None,
    };
    Some(Refresh { topic, serie })
}

/// The events that change a page, by name, as JSON for `live.js`.
pub fn events() -> &'static str {
    static EVENTS: OnceLock<String> = OnceLock::new();
    EVENTS.get_or_init(|| {
        let events: BTreeMap<String, Refresh> = NotificationType::ALL
            .iter()
            .filter_map(|kind| Some((format!("{kind:?}"), refresh(*kind)?)))
            .collect();
        serde_json::to_string(&events).unwrap_or_else(|_| "{}".to_owned())
    })
}

/// Something a page shows that events change.
#[derive(Debug, Clone, Copy)]
pub enum Part {
    /// Covers with their titles.
    Covers,
    /// `card.html`: covers with their chapters and what is left to read.
    Cards,
    LibraryTabs,
    /// Every tag, with its series counted.
    TagList,
    /// The tags to filter on.
    TagChoice,
    /// Persons with their posters.
    People,
    /// The persons filtered on.
    PersonChips,
    /// The newly added series, with their tags and credits.
    Featured,
    ContinueReading,
    /// The series read last, with their covers.
    History,
    /// All of a serie but its chapters.
    Serie,
    /// `chapters.html`: the chapters under their volumes, with their marks.
    ChapterList,
    RankNames,
    Stats,
}

impl Part {
    fn topics(self) -> &'static [Topic] {
        match self {
            Self::Covers => &[Topic::Series, Topic::Images],
            Self::Cards | Self::ContinueReading | Self::History => {
                &[Topic::Series, Topic::Images, Topic::Chapters, Topic::Reads]
            }
            Self::LibraryTabs => &[Topic::Libraries],
            Self::TagList => &[Topic::Series, Topic::Tags],
            Self::TagChoice => &[Topic::Tags],
            Self::People => &[Topic::Persons, Topic::People],
            Self::PersonChips => &[Topic::Persons],
            Self::Featured => &[Topic::Series, Topic::Images, Topic::Tags, Topic::Persons],
            Self::Serie => &[
                Topic::Series,
                Topic::Images,
                Topic::Libraries,
                Topic::Tags,
                Topic::Persons,
                Topic::Ranks,
            ],
            Self::ChapterList => &[Topic::Chapters, Topic::Volumes, Topic::Reads],
            Self::RankNames => &[Topic::Ranks],
            Self::Stats => &[Topic::Series, Topic::Chapters, Topic::Reads, Topic::Ranks],
        }
    }
}

/// The mark of a live page (`live.html`): what it listens to.
pub struct Live {
    pub topics: String,
    /// The one serie the page is about.
    pub serie: Option<i64>,
}

impl Live {
    pub fn of(parts: &[Part]) -> Self {
        let mut topics: Vec<Topic> = parts.iter().flat_map(|part| part.topics()).copied().collect();
        topics.sort_unstable();
        topics.dedup();
        Self {
            topics: topics.into_iter().map(Topic::name).collect::<Vec<_>>().join(" "),
            serie: None,
        }
    }

    pub fn about(self, serie: i64) -> Self {
        Self {
            serie: Some(serie),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const TOPICS: [Topic; 11] = [
        Topic::Series,
        Topic::Images,
        Topic::Chapters,
        Topic::Volumes,
        Topic::Reads,
        Topic::Libraries,
        Topic::Tags,
        Topic::Persons,
        Topic::People,
        Topic::Ranks,
        Topic::Page,
    ];

    #[test]
    fn a_topic_is_named_alike_in_the_events_and_on_the_pages() {
        for topic in TOPICS {
            assert_eq!(serde_json::to_value(topic).unwrap(), json!(topic.name()));
        }
    }

    #[test]
    fn events_are_told_by_their_wire_name_with_where_their_serie_is() {
        let events: Value = serde_json::from_str(events()).unwrap();
        assert_eq!(events["PosterUpdated"], json!({"topic": "images", "serie": "payload"}));
        assert_eq!(events["VolumeUpdated"], json!({"topic": "volumes", "serie": "serieId"}));
        assert_eq!(events["VolumeDeleted"], json!({"topic": "volumes"}));
        assert_eq!(events["FeatureModified"], json!({"topic": "page"}));
        assert_eq!(events["UserCreated"], Value::Null);
        for name in events.as_object().unwrap().keys() {
            assert!(
                serde_json::from_value::<NotificationType>(json!(name)).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_page_listens_to_what_its_parts_show_once_each() {
        let live = Live::of(&[Part::LibraryTabs, Part::Cards, Part::Covers]);
        assert_eq!(live.topics, "series images chapters reads libraries");
        assert_eq!(live.about(4).serie, Some(4));
    }
}
