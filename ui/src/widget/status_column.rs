use pwt::css;
use pwt::prelude::*;
use pwt::widget::{Column, Fa};

pub(crate) fn status_column(icon: Fa, text: String) -> Column {
    Column::new()
        .padding(4)
        .class(css::FlexFit)
        .class(css::AlignItems::Center)
        .class(css::JustifyContent::Center)
        .class(css::TextAlign::Center)
        .gap(2)
        .with_child(icon.large_4x())
        .with_child(text)
}
