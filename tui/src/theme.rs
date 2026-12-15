//! Colour depth detection and a compact palette for the operator shell.

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Ansi256,
    Mono,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Text,
    Muted,
    Accent,
    Ok,
    Warn,
    Danger,
}

/// Detect terminal colour support from the environment.
#[must_use]
pub fn detect_depth() -> ColorDepth {
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return ColorDepth::Mono;
    }
    let colorterm = std::env::var("COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        return ColorDepth::TrueColor;
    }
    let term = std::env::var("TERM").unwrap_or_default();
    if term.trim().is_empty() {
        return ColorDepth::Mono;
    }
    if term.contains("256color") || term.contains("kitty") || term.contains("ghostty") {
        return ColorDepth::Ansi256;
    }
    ColorDepth::Ansi256
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    depth: ColorDepth,
}

impl Theme {
    #[must_use]
    pub fn detect() -> Self {
        Self {
            depth: detect_depth(),
        }
    }

    #[must_use]
    pub fn from_depth(depth: ColorDepth) -> Self {
        Self { depth }
    }

    #[must_use]
    pub fn depth(&self) -> ColorDepth {
        self.depth
    }

    #[must_use]
    pub fn color(&self, tone: Tone) -> Color {
        match self.depth {
            ColorDepth::Mono => Color::Reset,
            ColorDepth::Ansi256 => Color::Indexed(ansi_256(tone)),
            ColorDepth::TrueColor => {
                let (r, g, b) = rgb(tone);
                Color::Rgb(r, g, b)
            }
        }
    }

    #[must_use]
    pub fn style(&self, tone: Tone) -> Style {
        Style::default().fg(self.color(tone))
    }

    #[must_use]
    pub fn bold(&self, tone: Tone) -> Style {
        self.style(tone).add_modifier(Modifier::BOLD)
    }
}

#[must_use]
pub fn rgb(tone: Tone) -> (u8, u8, u8) {
    match tone {
        Tone::Text => (226, 232, 240),
        Tone::Muted => (139, 152, 170),
        Tone::Accent => (96, 165, 230),
        Tone::Ok => (74, 190, 128),
        Tone::Warn => (224, 178, 74),
        Tone::Danger => (226, 96, 96),
    }
}

#[must_use]
pub fn ansi_256(tone: Tone) -> u8 {
    match tone {
        Tone::Text => 255,
        Tone::Muted => 245,
        Tone::Accent => 75,
        Tone::Ok => 78,
        Tone::Warn => 179,
        Tone::Danger => 167,
    }
}
