//! Structured details of an object, for what a tooltip would pack too densely: the dialog stays
//! open, and its text can be selected and copied.

use pwt::css::{Display, FontStyle};
use pwt::prelude::*;
use pwt::widget::{ActionIcon, Column, Container, Dialog, Tooltip};

/// A section of the details: an optional title and rows of a label and a text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DetailsSection {
    pub title: Option<String>,
    pub rows: Vec<(String, String)>,
}

impl DetailsSection {
    pub fn new(title: impl Into<Option<String>>) -> Self {
        Self {
            title: title.into(),
            rows: Vec::new(),
        }
    }

    pub fn row(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
        self.rows.push((label.into(), value.into()));
        self
    }

    /// Adds a row only if there is a value.
    pub fn optional_row(self, label: impl Into<String>, value: Option<String>) -> Self {
        match value {
            Some(value) => self.row(label, value),
            None => self,
        }
    }
}

/// Render the sections as a grid of labels and texts.
pub fn render_details(sections: &[DetailsSection]) -> Html {
    let mut column = Column::new().gap(4).style("user-select", "text");
    for section in sections {
        let mut grid = Container::new()
            .class(Display::Grid)
            .class("pwt-gap-2")
            .style("grid-template-columns", "max-content 1fr");
        for (label, value) in &section.rows {
            grid.add_child(Container::new().with_child(label.clone()));
            // errors can be long and span several lines
            grid.add_child(
                Container::new()
                    .style("white-space", "pre-wrap")
                    .style("overflow-wrap", "anywhere")
                    .with_child(value.clone()),
            );
        }
        column.add_child(
            Column::new()
                .gap(2)
                .with_optional_child(section.title.as_ref().map(|title| {
                    Container::new()
                        .class(FontStyle::TitleMedium)
                        .with_child(title.clone())
                }))
                .with_child(grid),
        );
    }
    column.into()
}

/// A dialog with the details, closed with its close button or Escape. Long texts wrap instead of
/// widening it beyond a width that is still easy to read.
pub fn details_dialog(
    title: impl Into<AttrValue>,
    sections: &[DetailsSection],
    on_close: Callback<()>,
) -> Dialog {
    Dialog::new(title)
        .resizable(true)
        .min_width(400)
        .max_width("min(800px, 95vw)")
        .max_height("80vh")
        .on_close(on_close)
        .with_child(
            Container::new()
                .padding(4)
                .style("overflow", "auto")
                .with_child(render_details(sections)),
        )
}

/// The information icon that opens the details, named by `label` in its tooltip and for screen
/// readers.
///
/// Like any action icon, it is left out of the tab order unless `tabindex` says otherwise: in a
/// table cell the keyboard reaches it through the table (F2), elsewhere it needs `Some(0)`.
pub fn details_action(label: String, tabindex: Option<i32>, on_details: Callback<()>) -> Tooltip {
    Tooltip::new(
        ActionIcon::new("fa fa-fw fa-info-circle")
            .tabindex(tabindex)
            .aria_label(label.clone())
            .on_activate(move |_| on_details.emit(())),
    )
    .tip(label)
}
