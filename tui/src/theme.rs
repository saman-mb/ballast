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

    #[must_use]
    pub fn canvas(&self) -> Style {
        match self.depth {
            ColorDepth::TrueColor => Style::default()
                .bg(Color::Rgb(17, 29, 41))
                .fg(self.color(Tone::Text)),
            ColorDepth::Ansi256 => Style::default().fg(self.color(Tone::Text)),
            ColorDepth::Mono => Style::default(),
        }
    }

    #[must_use]
    pub fn border_style(&self) -> Style {
        match self.depth {
            ColorDepth::TrueColor => Style::default().fg(Color::Rgb(61, 82, 99)),
            _ => self.style(Tone::Muted),
        }
    }

    #[must_use]
    pub fn surface_highlight(&self) -> Style {
        match self.depth {
            ColorDepth::Mono => Style::default().add_modifier(Modifier::REVERSED),
            ColorDepth::Ansi256 => Style::default()
                .bg(Color::Indexed(236))
                .fg(self.color(Tone::Text)),
            ColorDepth::TrueColor => Style::default()
                .bg(Color::Rgb(27, 42, 56))
                .fg(self.color(Tone::Text)),
        }
    }

    #[must_use]
    pub fn pill(&self, tone: Tone) -> Style {
        match self.depth {
            ColorDepth::Mono => Style::default().add_modifier(Modifier::BOLD),
            ColorDepth::Ansi256 => Style::default()
                .bg(Color::Indexed(236))
                .fg(self.color(tone))
                .add_modifier(Modifier::BOLD),
            ColorDepth::TrueColor => Style::default()
                .bg(Color::Rgb(27, 42, 56))
                .fg(self.color(tone))
                .add_modifier(Modifier::BOLD),
        }
    }

    #[must_use]
    pub fn pixel_color(&self, px: char) -> Color {
        match self.depth {
            ColorDepth::Mono => Color::Reset,
            ColorDepth::Ansi256 => match px {
                '.' => Color::Reset,
                'S' => Color::Indexed(222),
                'B' => Color::Indexed(179),
                'H' => Color::Indexed(137),
                'K' => Color::Indexed(95),
                'W' => Color::Indexed(66),
                'w' => Color::Indexed(24),
                _ => Color::Reset,
            },
            ColorDepth::TrueColor => match px {
                '.' => Color::Rgb(17, 29, 41),
                'S' => Color::Rgb(232, 201, 127),
                'B' => Color::Rgb(201, 164, 92),
                'H' => Color::Rgb(181, 142, 72),
                'K' => Color::Rgb(140, 111, 58),
                'W' => Color::Rgb(74, 98, 116),
                'w' => Color::Rgb(37, 55, 70),
                _ => Color::Rgb(17, 29, 41),
            },
        }
    }
}

#[must_use]
pub fn rgb(tone: Tone) -> (u8, u8, u8) {
    match tone {
        Tone::Text => (232, 236, 238),
        Tone::Muted => (111, 133, 150),
        Tone::Accent => (201, 164, 92),
        Tone::Ok => (79, 168, 139),
        Tone::Warn => (226, 193, 122),
        Tone::Danger => (209, 102, 90),
    }
}

#[must_use]
pub fn ansi_256(tone: Tone) -> u8 {
    match tone {
        Tone::Text => 255,
        Tone::Muted => 66,
        Tone::Accent => 179,
        Tone::Ok => 72,
        Tone::Warn => 222,
        Tone::Danger => 167,
    }
}
