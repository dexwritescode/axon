//! The status line below the input: the items the user picked, in order.

use std::str::FromStr;

use axon_protocol::PermissionMode;
use ratatui::{
    style::Stylize,
    text::{Line, Span},
};

use crate::app::App;
use crate::theme;

const INDENT: &str = "  ";

/// What the status line shows, in order; with no items there is no line.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLine(Vec<Item>);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    /// The context in use, of the model's limit.
    Context,
}

impl Item {
    const ALL: [(&str, Self); 1] = [("context", Self::Context)];

    /// What it shows; None when it has nothing to show.
    fn text(self, app: &App) -> Option<String> {
        match self {
            Self::Context => Some(context(app.context_used?, app.context_limit)),
        }
    }
}

impl Default for StatusLine {
    fn default() -> Self {
        Self(vec![Item::Context])
    }
}

impl FromStr for StatusLine {
    type Err = String;

    /// Item names separated by commas, or `none`.
    fn from_str(text: &str) -> Result<Self, String> {
        if text.trim() == "none" {
            return Ok(Self(Vec::new()));
        }
        let items = text.split(',').map(|name| {
            let name = name.trim();
            Item::ALL
                .into_iter()
                .find(|(known, _)| *known == name)
                .map(|(_, item)| item)
                .ok_or_else(|| {
                    let known = Item::ALL.map(|(known, _)| known).join(", ");
                    format!("unknown item {name:?}; use none, or a list of: {known}")
                })
        });
        Ok(Self(items.collect::<Result<_, _>>()?))
    }
}

impl StatusLine {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The permission mode first, unless it's `ask`: shown even when no
    /// items are, so `auto` is never on unseen.
    pub(crate) fn line(&self, app: &App) -> Line<'static> {
        let texts: Vec<String> = self.0.iter().filter_map(|item| item.text(app)).collect();
        let mut spans = vec![Span::from(INDENT)];
        let mode = match app.mode {
            PermissionMode::Ask => None,
            PermissionMode::AcceptEdits => Some(Span::from("accept-edits").fg(theme::MUTED)),
            PermissionMode::Auto => Some(Span::from("auto").fg(theme::AUTO_MODE).bold()),
        };
        if let Some(mode) = mode {
            spans.push(mode);
            if !texts.is_empty() {
                spans.push(Span::from(" · ").fg(theme::MUTED));
            }
        }
        spans.push(Span::from(texts.join(" · ")).fg(theme::MUTED));
        Line::from(spans)
    }
}

/// `48k / 65k context · 74 %`, or `48k context` without a limit.
fn context(used: u64, limit: Option<u64>) -> String {
    let used_text = tokens(used);
    match limit.filter(|limit| *limit > 0) {
        Some(limit) => {
            let percent = used.saturating_mul(100) / limit;
            format!("{used_text} / {} context · {percent} %", tokens(limit))
        }
        None => format!("{used_text} context"),
    }
}

/// `950` or `48k`.
fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        _ => format!("{}k", n / 1000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_read_in_order_and_none_turns_the_line_off() {
        let parse = |text: &str| text.parse::<StatusLine>();
        assert_eq!(parse("context"), Ok(StatusLine::default()));
        assert_eq!(
            parse("context, context"),
            Ok(StatusLine(vec![Item::Context, Item::Context]))
        );
        assert!(parse("none").unwrap().is_empty());
        assert_eq!(
            parse("contxt").unwrap_err(),
            "unknown item \"contxt\"; use none, or a list of: context"
        );
        assert!(parse("context,none").is_err());
        assert!(parse("context,").is_err());
    }

    #[test]
    fn the_context_shows_what_is_used_of_the_limit() {
        let line = |context_used, context_limit| {
            let app = App {
                context_used,
                context_limit,
                ..App::default()
            };
            StatusLine::default().line(&app).to_string()
        };
        let limit = Some(65_536);
        assert_eq!(line(Some(48_600), limit), "  48k / 65k context · 74 %");
        assert_eq!(line(Some(950), limit), "  950 / 65k context · 1 %");
        assert_eq!(line(Some(70_000), limit), "  70k / 65k context · 106 %");
        assert_eq!(line(Some(48_600), None), "  48k context");
        assert_eq!(line(Some(48_600), Some(0)), "  48k context");
        assert_eq!(line(None, limit), "  ");
    }
}
