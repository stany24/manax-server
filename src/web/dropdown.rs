//! The in-app dropdown, in place of the browser's `<select>`: a `details` panel of radio buttons, one row per choice.
//! `ui.js` shows the choice made on the button and closes the panel.

use askama::Template;

pub struct Choice {
    value: String,
    label: &'static str,
    /// A label of the database, shown instead of `label`.
    name: Option<String>,
    selected: bool,
}

impl Choice {
    pub fn new(value: &str, label: &'static str, selected: bool) -> Self {
        Self {
            value: value.to_string(),
            label,
            name: None,
            selected,
        }
    }

    pub fn named(value: i64, name: String, selected: bool) -> Self {
        Self {
            value: value.to_string(),
            label: "",
            name: Some(name),
            selected,
        }
    }

    fn text(&self) -> &str {
        self.name.as_deref().unwrap_or(self.label)
    }
}

#[derive(Template)]
#[template(path = "dropdown.html")]
pub struct Dropdown {
    /// What is chosen, read with the button and shown on hover.
    label: &'static str,
    /// The name of the radio buttons: the field the choice is sent as.
    name: &'static str,
    choices: Vec<Choice>,
}

impl Dropdown {
    pub fn new(label: &'static str, name: &'static str, choices: Vec<Choice>) -> Self {
        Self { label, name, choices }
    }

    fn current(&self) -> &str {
        self.choices
            .iter()
            .find(|choice| choice.selected)
            .map_or("", Choice::text)
    }
}
