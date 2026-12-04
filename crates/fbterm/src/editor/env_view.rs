//! The environment section of a local profile's form.

use iced::widget::{button, column, row, text, text_input};
use iced::{Alignment, Element, Length, Padding};

use super::env::EnvRow;
use super::view::msg;
use super::{EditorMsg, LocalDraft};
use crate::app::Message;
use crate::theme::{Tokens, UI_FONT};
use crate::ui::{self, MONO};

/// A text field whose edits carry the row index.
fn env_input<'a>(
    t: &'static Tokens,
    placeholder: &str,
    value: &str,
    editable: bool,
    on_input: impl Fn(String) -> EditorMsg + 'a,
) -> text_input::TextInput<'a, Message> {
    text_input(placeholder, value)
        .on_input_maybe(editable.then_some(move |v| msg(on_input(v))))
        .font(MONO)
        .size(13)
        .padding(Padding::from([7.0, 10.0]))
        .style(move |_, s| ui::input_style(t, s))
}

fn env_row<'a>(
    t: &'static Tokens,
    i: usize,
    row: &'a EnvRow,
    editable: bool,
) -> Element<'a, Message> {
    let remove = button(ui::icon(ui::ICON_X, 13.0, t.text_secondary))
        .on_press_maybe(editable.then(|| msg(EditorMsg::EnvRemove(i))))
        .padding(5)
        .style(move |_, st| ui::ghost(t, st));
    row![
        env_input(t, "NAME", &row.name, editable, move |v| {
            EditorMsg::EnvName(i, v)
        })
        .width(220),
        env_input(t, "value", &row.value, editable, move |v| {
            EditorMsg::EnvValue(i, v)
        })
        .width(Length::Fill),
        remove,
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

pub(super) fn environment<'a>(
    t: &'static Tokens,
    l: &'a LocalDraft,
    editable: bool,
) -> Element<'a, Message> {
    let mut col = column![].spacing(8);
    for (i, row) in l.env.iter().enumerate() {
        col = col.push(env_row(t, i, row, editable));
    }
    col.push(ui::text_button(
        t,
        "Add variable",
        editable.then(|| msg(EditorMsg::EnvAdd)),
        ui::secondary,
    ))
    .push(
        text("Saved as plain text in profiles.toml. Do not put passwords or tokens here.")
            .font(UI_FONT)
            .size(12.5)
            .color(t.text_muted),
    )
    .into()
}
