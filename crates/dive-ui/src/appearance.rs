use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const MIN_UI_FONT_SIZE: u16 = 12;
pub const MAX_UI_FONT_SIZE: u16 = 20;
pub const DEFAULT_UI_FONT_SIZE: u16 = 14;

pub const MIN_CODE_FONT_SIZE: u16 = 10;
pub const MAX_CODE_FONT_SIZE: u16 = 20;
pub const DEFAULT_CODE_FONT_SIZE: u16 = 12;

pub const MIN_TERMINAL_FONT_SIZE: u16 = 8;
pub const MAX_TERMINAL_FONT_SIZE: u16 = 20;
pub const DEFAULT_TERMINAL_FONT_SIZE: u16 = 12;

pub const DEFAULT_UI_FONT: &str = ".SystemUIFont";
pub const DEFAULT_MONO_FONT: &str = "Menlo";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontTarget {
    Ui,
    Code,
    Terminal,
}

impl FontTarget {
    pub fn id(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::Code => "code",
            Self::Terminal => "terminal",
        }
    }

    pub fn default_label(self) -> &'static str {
        match self {
            Self::Ui => "System Default",
            Self::Code | Self::Terminal => "Menlo (Default)",
        }
    }

    pub fn size_bounds(self) -> (u16, u16, u16) {
        match self {
            Self::Ui => (MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE, DEFAULT_UI_FONT_SIZE),
            Self::Code => (
                MIN_CODE_FONT_SIZE,
                MAX_CODE_FONT_SIZE,
                DEFAULT_CODE_FONT_SIZE,
            ),
            Self::Terminal => (
                MIN_TERMINAL_FONT_SIZE,
                MAX_TERMINAL_FONT_SIZE,
                DEFAULT_TERMINAL_FONT_SIZE,
            ),
        }
    }
}

pub fn collect_system_fonts(raw: Vec<String>) -> Vec<String> {
    let mut fonts: Vec<String> = raw
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.starts_with('.'))
        .collect();
    fonts.sort_by_key(|a| a.to_ascii_lowercase());
    fonts.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    fonts
}

pub fn filter_system_fonts<'a>(fonts: &'a [String], query: &str) -> Vec<&'a str> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return fonts.iter().map(String::as_str).collect();
    }
    let mut prefix = Vec::new();
    let mut contains = Vec::new();
    for f in fonts {
        let lower = f.to_ascii_lowercase();
        if lower.starts_with(&q) {
            prefix.push(f.as_str());
        } else if lower.contains(&q) {
            contains.push(f.as_str());
        }
    }
    prefix.extend(contains);
    prefix
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    #[default]
    Dive,
    Ocean,
    Grove,
    Ember,
    Iris,
    Rose,
    TokyoNight,
    Catppuccin,
}

impl ThemePreset {
    pub const ALL: [Self; 8] = [
        Self::Dive,
        Self::Ocean,
        Self::Grove,
        Self::Ember,
        Self::Iris,
        Self::Rose,
        Self::TokyoNight,
        Self::Catppuccin,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Dive => "dive",
            Self::Ocean => "ocean",
            Self::Grove => "grove",
            Self::Ember => "ember",
            Self::Iris => "iris",
            Self::Rose => "rose",
            Self::TokyoNight => "tokyo-night",
            Self::Catppuccin => "catppuccin",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dive => "Dive",
            Self::Ocean => "Ocean",
            Self::Grove => "Grove",
            Self::Ember => "Ember",
            Self::Iris => "Iris",
            Self::Rose => "T3 Rose",
            Self::TokyoNight => "Tokyo Night",
            Self::Catppuccin => "Catppuccin",
        }
    }

    pub fn palette(self, mode: ThemeMode) -> ThemePalette {
        match (self, mode) {
            (Self::Dive, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x111217,
                sidebar: 0x0c0d11,
                surface: 0x151720,
                surface_raised: 0x181b25,
                surface_overlay: 0x161820,
                row_hover: 0x161922,
                row_active: 0x1b1e28,
                input_bg: 0x13151c,
                border: 0x222532,
                border_subtle: 0x1c1e26,
                border_strong: 0x2c3040,
                text: 0xf3f4f6,
                text_secondary: 0xd1d5db,
                text_muted: 0x8b92a5,
                text_faint: 0x525866,
                accent: 0x38bdf8,
                accent_surface: 0x152538,
                success: 0x34d399,
                warning: 0xfbbf24,
                error: 0xf87171,
                error_surface: 0x2d171c,
                code_bg: 0x0d0f15,
                code_header_bg: 0x131620,
                code_fg: 0xd1d5db,
                terminal_bg: 0x0b0d12,
                terminal_fg: 0xe5e7eb,
                terminal_cursor: 0x38bdf8,
                terminal_ansi: ANSI_DARK,
            },
            (Self::Dive, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xfcfcfc,
                sidebar: 0xf4f4f6,
                surface: 0xffffff,
                surface_raised: 0xf7f7f9,
                surface_overlay: 0xffffff,
                row_hover: 0xededf1,
                row_active: 0xe5e7ee,
                input_bg: 0xffffff,
                border: 0xe4e4e7,
                border_subtle: 0xededf0,
                border_strong: 0xd4d4d8,
                text: 0x18181b,
                text_secondary: 0x3f3f46,
                text_muted: 0x71717a,
                text_faint: 0xa1a1aa,
                accent: 0x1b4ed8,
                accent_surface: 0xe0e7ff,
                success: 0x059669,
                warning: 0xd97706,
                error: 0xdc2626,
                error_surface: 0xfee2e2,
                code_bg: 0xf6f6f8,
                code_header_bg: 0xeeeef2,
                code_fg: 0x27272a,
                terminal_bg: 0xfafafb,
                terminal_fg: 0x27272a,
                terminal_cursor: 0x1b4ed8,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::Ocean, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x101824,
                sidebar: 0x0b121c,
                surface: 0x152030,
                surface_raised: 0x1a273a,
                surface_overlay: 0x142030,
                row_hover: 0x182538,
                row_active: 0x1f3048,
                input_bg: 0x111a28,
                border: 0x24364e,
                border_subtle: 0x1b293c,
                border_strong: 0x314968,
                text: 0xf0f6fc,
                text_secondary: 0xc9d9ea,
                text_muted: 0x7f97b2,
                text_faint: 0x4d647e,
                accent: 0x56b6f5,
                accent_surface: 0x16314a,
                success: 0x34d399,
                warning: 0xfbbf24,
                error: 0xf87171,
                error_surface: 0x311924,
                code_bg: 0x0c131e,
                code_header_bg: 0x131d2c,
                code_fg: 0xd3e2f0,
                terminal_bg: 0x0b121c,
                terminal_fg: 0xe6f0fa,
                terminal_cursor: 0x56b6f5,
                terminal_ansi: ANSI_DARK,
            },
            (Self::Ocean, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xf5f8fb,
                sidebar: 0xebf1f7,
                surface: 0xfafcfe,
                surface_raised: 0xf0f5fa,
                surface_overlay: 0xffffff,
                row_hover: 0xe2ebf4,
                row_active: 0xd6e4f2,
                input_bg: 0xffffff,
                border: 0xd2dfec,
                border_subtle: 0xe1eaf3,
                border_strong: 0xb9cde0,
                text: 0x152232,
                text_secondary: 0x33475c,
                text_muted: 0x62778d,
                text_faint: 0x8ea2b8,
                accent: 0x0284c7,
                accent_surface: 0xdbeafe,
                success: 0x059669,
                warning: 0xd97706,
                error: 0xdc2626,
                error_surface: 0xfee2e2,
                code_bg: 0xedf3f8,
                code_header_bg: 0xe3ecf5,
                code_fg: 0x1e2f42,
                terminal_bg: 0xf4f8fc,
                terminal_fg: 0x1e2f42,
                terminal_cursor: 0x0284c7,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::Grove, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x121c17,
                sidebar: 0x0d1511,
                surface: 0x17241e,
                surface_raised: 0x1d2d25,
                surface_overlay: 0x16221c,
                row_hover: 0x1a2a22,
                row_active: 0x22362c,
                input_bg: 0x131e18,
                border: 0x283e33,
                border_subtle: 0x1e3027,
                border_strong: 0x365244,
                text: 0xf1f7f4,
                text_secondary: 0xcbe0d4,
                text_muted: 0x82a090,
                text_faint: 0x4f6b5c,
                accent: 0x4ade80,
                accent_surface: 0x183827,
                success: 0x34d399,
                warning: 0xfbbf24,
                error: 0xf87171,
                error_surface: 0x331b1d,
                code_bg: 0x0e1612,
                code_header_bg: 0x14201a,
                code_fg: 0xd4e7dc,
                terminal_bg: 0x0d1511,
                terminal_fg: 0xeaf4ee,
                terminal_cursor: 0x4ade80,
                terminal_ansi: ANSI_DARK,
            },
            (Self::Grove, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xf5f9f6,
                sidebar: 0xebf2ed,
                surface: 0xfbfdfb,
                surface_raised: 0xf0f6f2,
                surface_overlay: 0xffffff,
                row_hover: 0xe1ece4,
                row_active: 0xd5e6da,
                input_bg: 0xffffff,
                border: 0xcfded4,
                border_subtle: 0xdfeae2,
                border_strong: 0xb6ccbe,
                text: 0x18261e,
                text_secondary: 0x354b3e,
                text_muted: 0x627a6c,
                text_faint: 0x8fa698,
                accent: 0x15803d,
                accent_surface: 0xdcfce7,
                success: 0x059669,
                warning: 0xd97706,
                error: 0xdc2626,
                error_surface: 0xfee2e2,
                code_bg: 0xedf4ef,
                code_header_bg: 0xe3ede6,
                code_fg: 0x1e3026,
                terminal_bg: 0xf4f8f5,
                terminal_fg: 0x1e3026,
                terminal_cursor: 0x15803d,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::Ember, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x1b1512,
                sidebar: 0x14100d,
                surface: 0x221b17,
                surface_raised: 0x2a211c,
                surface_overlay: 0x211a16,
                row_hover: 0x261e19,
                row_active: 0x332720,
                input_bg: 0x1d1613,
                border: 0x3a2d25,
                border_subtle: 0x2b211c,
                border_strong: 0x4e3c31,
                text: 0xfaf4ef,
                text_secondary: 0xe3d4c8,
                text_muted: 0xa48c7b,
                text_faint: 0x6c594c,
                accent: 0xf59e0b,
                accent_surface: 0x3b2712,
                success: 0x34d399,
                warning: 0xfbbf24,
                error: 0xf87171,
                error_surface: 0x381919,
                code_bg: 0x15100e,
                code_header_bg: 0x1e1713,
                code_fg: 0xe8dad0,
                terminal_bg: 0x14100d,
                terminal_fg: 0xf4eae1,
                terminal_cursor: 0xf59e0b,
                terminal_ansi: ANSI_DARK,
            },
            (Self::Ember, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xfbf8f5,
                sidebar: 0xf3ede7,
                surface: 0xfffdfb,
                surface_raised: 0xf7f2ec,
                surface_overlay: 0xffffff,
                row_hover: 0xebe3da,
                row_active: 0xe3d8cb,
                input_bg: 0xffffff,
                border: 0xe1d6ca,
                border_subtle: 0xede5dc,
                border_strong: 0xcfc0b0,
                text: 0x271d16,
                text_secondary: 0x4b3b30,
                text_muted: 0x7d6859,
                text_faint: 0xa89485,
                accent: 0xc2410c,
                accent_surface: 0xffedd5,
                success: 0x059669,
                warning: 0xd97706,
                error: 0xdc2626,
                error_surface: 0xfee2e2,
                code_bg: 0xf3ede6,
                code_header_bg: 0xebe3d9,
                code_fg: 0x33251c,
                terminal_bg: 0xfaf7f3,
                terminal_fg: 0x33251c,
                terminal_cursor: 0xc2410c,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::Iris, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x161321,
                sidebar: 0x110e1a,
                surface: 0x1c182a,
                surface_raised: 0x231e35,
                surface_overlay: 0x1b1729,
                row_hover: 0x211c32,
                row_active: 0x2b2442,
                input_bg: 0x181424,
                border: 0x332b4d,
                border_subtle: 0x252038,
                border_strong: 0x453b66,
                text: 0xf5f3ff,
                text_secondary: 0xd8d1ef,
                text_muted: 0x958ab8,
                text_faint: 0x5d547c,
                accent: 0xa78bfa,
                accent_surface: 0x2c204d,
                success: 0x34d399,
                warning: 0xfbbf24,
                error: 0xf87171,
                error_surface: 0x341724,
                code_bg: 0x110e1b,
                code_header_bg: 0x191527,
                code_fg: 0xded8f4,
                terminal_bg: 0x110e1a,
                terminal_fg: 0xede9fe,
                terminal_cursor: 0xa78bfa,
                terminal_ansi: ANSI_DARK,
            },
            (Self::Iris, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xf8f6fc,
                sidebar: 0xf0ecf7,
                surface: 0xfdfcff,
                surface_raised: 0xf4f0fa,
                surface_overlay: 0xffffff,
                row_hover: 0xe8e2f4,
                row_active: 0xded5f0,
                input_bg: 0xffffff,
                border: 0xdad2ea,
                border_subtle: 0xe8e2f3,
                border_strong: 0xc4b8dc,
                text: 0x1f1930,
                text_secondary: 0x413659,
                text_muted: 0x71648c,
                text_faint: 0x9f94b8,
                accent: 0x7c3aed,
                accent_surface: 0xede9fe,
                success: 0x059669,
                warning: 0xd97706,
                error: 0xdc2626,
                error_surface: 0xfee2e2,
                code_bg: 0xf1edf8,
                code_header_bg: 0xe8e2f3,
                code_fg: 0x2b2242,
                terminal_bg: 0xf7f5fb,
                terminal_fg: 0x2b2242,
                terminal_cursor: 0x7c3aed,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::Rose, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x1c141d,
                sidebar: 0x150f16,
                surface: 0x241a25,
                surface_raised: 0x2c202d,
                surface_overlay: 0x221823,
                row_hover: 0x291d2b,
                row_active: 0x362438,
                input_bg: 0x1e151f,
                border: 0x3f2a40,
                border_subtle: 0x2e1f30,
                border_strong: 0x543855,
                text: 0xfdf2f8,
                text_secondary: 0xe9cde0,
                text_muted: 0xb18aa6,
                text_faint: 0x73546b,
                accent: 0xf472b6,
                accent_surface: 0x441b35,
                success: 0x34d399,
                warning: 0xfbbf24,
                error: 0xfb7185,
                error_surface: 0x3c1622,
                code_bg: 0x160f17,
                code_header_bg: 0x201622,
                code_fg: 0xf0d7e8,
                terminal_bg: 0x150f16,
                terminal_fg: 0xf9e6f2,
                terminal_cursor: 0xf472b6,
                terminal_ansi: ANSI_DARK,
            },
            (Self::Rose, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xfdf7fb,
                sidebar: 0xf6ebf3,
                surface: 0xffffff,
                surface_raised: 0xf9f1f7,
                surface_overlay: 0xffffff,
                row_hover: 0xf1e1ec,
                row_active: 0xead4e4,
                input_bg: 0xffffff,
                border: 0xe6cfe0,
                border_subtle: 0xf0e0ec,
                border_strong: 0xd5b4cc,
                text: 0x33182c,
                text_secondary: 0x59314f,
                text_muted: 0x8c5a7e,
                text_faint: 0xb88fad,
                accent: 0xdb2777,
                accent_surface: 0xfce7f3,
                success: 0x059669,
                warning: 0xd97706,
                error: 0xdc2626,
                error_surface: 0xfee2e2,
                code_bg: 0xf6edf3,
                code_header_bg: 0xefe1eb,
                code_fg: 0x422139,
                terminal_bg: 0xfcf5fa,
                terminal_fg: 0x422139,
                terminal_cursor: 0xdb2777,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::TokyoNight, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x1a1b26,
                sidebar: 0x16161e,
                surface: 0x1f2335,
                surface_raised: 0x24283b,
                surface_overlay: 0x1f2335,
                row_hover: 0x24283b,
                row_active: 0x292e42,
                input_bg: 0x16161e,
                border: 0x2f3549,
                border_subtle: 0x24283b,
                border_strong: 0x3b4261,
                text: 0xc0caf5,
                text_secondary: 0xa9b1d6,
                text_muted: 0x787c99,
                text_faint: 0x565f89,
                accent: 0x7aa2f7,
                accent_surface: 0x23304f,
                success: 0x9ece6a,
                warning: 0xe0af68,
                error: 0xf7768e,
                error_surface: 0x331d26,
                code_bg: 0x16161e,
                code_header_bg: 0x1d202f,
                code_fg: 0xc0caf5,
                terminal_bg: 0x15161e,
                terminal_fg: 0xc0caf5,
                terminal_cursor: 0x7aa2f7,
                terminal_ansi: [
                    0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
                    0x414868, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xc0caf5,
                ],
            },
            (Self::TokyoNight, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xe6e7ed,
                sidebar: 0xdcdde5,
                surface: 0xf2f3f7,
                surface_raised: 0xeaebf0,
                surface_overlay: 0xf7f8fb,
                row_hover: 0xd5d6e0,
                row_active: 0xcaccd8,
                input_bg: 0xf7f8fb,
                border: 0xc4c6d4,
                border_subtle: 0xd4d6e0,
                border_strong: 0xb0b3c6,
                text: 0x343b58,
                text_secondary: 0x4c5374,
                text_muted: 0x6c7290,
                text_faint: 0x8990b3,
                accent: 0x2e7de9,
                accent_surface: 0xd4e2f8,
                success: 0x587539,
                warning: 0x8c6c3e,
                error: 0xc64343,
                error_surface: 0xf5d6d9,
                code_bg: 0xdfe1e8,
                code_header_bg: 0xd5d7e0,
                code_fg: 0x343b58,
                terminal_bg: 0xe1e2e7,
                terminal_fg: 0x3760bf,
                terminal_cursor: 0x2e7de9,
                terminal_ansi: ANSI_LIGHT,
            },
            (Self::Catppuccin, ThemeMode::Dark) => ThemePalette {
                is_dark: true,
                canvas: 0x1e1e2e,
                sidebar: 0x181825,
                surface: 0x242436,
                surface_raised: 0x2b2b40,
                surface_overlay: 0x232334,
                row_hover: 0x2a2a3e,
                row_active: 0x313244,
                input_bg: 0x181825,
                border: 0x36374b,
                border_subtle: 0x2a2b3d,
                border_strong: 0x45475a,
                text: 0xcdd6f4,
                text_secondary: 0xbac2de,
                text_muted: 0x9399b2,
                text_faint: 0x6c7086,
                accent: 0x89b4fa,
                accent_surface: 0x283552,
                success: 0xa6e3a1,
                warning: 0xf9e2af,
                error: 0xf38ba8,
                error_surface: 0x3b222e,
                code_bg: 0x181825,
                code_header_bg: 0x1e1e2e,
                code_fg: 0xcdd6f4,
                terminal_bg: 0x11111b,
                terminal_fg: 0xcdd6f4,
                terminal_cursor: 0xf5e0dc,
                terminal_ansi: [
                    0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de,
                    0x585b70, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
                ],
            },
            (Self::Catppuccin, ThemeMode::Light) => ThemePalette {
                is_dark: false,
                canvas: 0xeff1f5,
                sidebar: 0xe6e9ef,
                surface: 0xf7f8fb,
                surface_raised: 0xf2f4f8,
                surface_overlay: 0xffffff,
                row_hover: 0xdce0e8,
                row_active: 0xd2d6e0,
                input_bg: 0xffffff,
                border: 0xccd0da,
                border_subtle: 0xdce0e8,
                border_strong: 0xbcc0cc,
                text: 0x4c4f69,
                text_secondary: 0x5c5f77,
                text_muted: 0x7c7f93,
                text_faint: 0x9ca0b0,
                accent: 0x1e66f5,
                accent_surface: 0xd8e4fb,
                success: 0x40a02b,
                warning: 0xdf8e1d,
                error: 0xd20f39,
                error_surface: 0xf8d7df,
                code_bg: 0xe6e9ef,
                code_header_bg: 0xdce0e8,
                code_fg: 0x4c4f69,
                terminal_bg: 0xeff1f5,
                terminal_fg: 0x4c4f69,
                terminal_cursor: 0xdc8a78,
                terminal_ansi: ANSI_LIGHT,
            },
        }
    }
}

const ANSI_DARK: [u32; 16] = [
    0x1f232d, 0xf87171, 0x34d399, 0xfbbf24, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xd1d5db, 0x6b7280,
    0xfca5a5, 0x6ee7b7, 0xfde68a, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xf9fafb,
];

const ANSI_LIGHT: [u32; 16] = [
    0x27272a, 0xdc2626, 0x059669, 0xd97706, 0x2563eb, 0x9333ea, 0x0891b2, 0x52525b, 0x71717a,
    0xef4444, 0x10b981, 0xf59e0b, 0x3b82f6, 0xa855f7, 0x06b6d4, 0x18181b,
];

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub canvas: u32,
    pub sidebar: u32,
    pub surface: u32,
    pub surface_raised: u32,
    pub surface_overlay: u32,
    pub row_hover: u32,
    pub row_active: u32,
    pub input_bg: u32,
    pub border: u32,
    pub border_subtle: u32,
    pub border_strong: u32,
    pub text: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub text_faint: u32,
    pub accent: u32,
    pub accent_surface: u32,
    pub success: u32,
    pub warning: u32,
    pub error: u32,
    pub error_surface: u32,
    pub code_bg: u32,
    pub code_header_bg: u32,
    pub code_fg: u32,
    pub terminal_bg: u32,
    pub terminal_fg: u32,
    pub terminal_cursor: u32,
    pub terminal_ansi: [u32; 16],
}

impl ThemePalette {
    pub fn swatches(self) -> [u32; 4] {
        [self.canvas, self.sidebar, self.accent, self.text]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinkOpenTarget {
    #[default]
    SidePanel,
    DefaultBrowser,
}

impl LinkOpenTarget {
    pub fn inverted(self) -> Self {
        match self {
            Self::SidePanel => Self::DefaultBrowser,
            Self::DefaultBrowser => Self::SidePanel,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub theme: ThemePreset,
    pub mode: ThemeMode,
    pub ui_font: String,
    pub ui_font_size: u16,
    pub code_font: String,
    pub code_font_size: u16,
    pub terminal_font: String,
    pub terminal_font_size: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub favorite_models: Vec<String>,
    #[serde(default)]
    pub link_open_target: LinkOpenTarget,
    #[serde(default = "default_true")]
    pub cmd_click_inverts_link_target: bool,
    #[serde(default)]
    pub working_expanded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_projects: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_last_used: BTreeMap<String, i64>,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            theme: ThemePreset::Dive,
            mode: ThemeMode::Dark,
            ui_font: String::new(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            code_font: String::new(),
            code_font_size: DEFAULT_CODE_FONT_SIZE,
            terminal_font: String::new(),
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE,
            favorite_models: Vec::new(),
            link_open_target: LinkOpenTarget::SidePanel,
            cmd_click_inverts_link_target: true,
            working_expanded: false,
            pinned_projects: Vec::new(),
            project_last_used: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppearanceStore {
    path: PathBuf,
    pub config: AppearanceConfig,
}

impl AppearanceStore {
    pub fn load_default() -> Self {
        let path = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".dive")
            .join("appearance.json");
        let mut config = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<AppearanceConfig>(&s).ok())
            .unwrap_or_default();
        config.ui_font_size = config
            .ui_font_size
            .clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE);
        config.code_font_size = config
            .code_font_size
            .clamp(MIN_CODE_FONT_SIZE, MAX_CODE_FONT_SIZE);
        config.terminal_font_size = config
            .terminal_font_size
            .clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
        Self { path, config }
    }

    pub fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.config) {
            let _ = std::fs::write(&self.path, format!("{json}\n"));
        }
    }

    pub fn palette(&self) -> ThemePalette {
        self.config.theme.palette(self.config.mode)
    }

    pub fn ui_font(&self) -> &str {
        if self.config.ui_font.trim().is_empty() {
            DEFAULT_UI_FONT
        } else {
            self.config.ui_font.trim()
        }
    }

    pub fn code_font(&self) -> &str {
        if self.config.code_font.trim().is_empty() {
            DEFAULT_MONO_FONT
        } else {
            self.config.code_font.trim()
        }
    }

    pub fn terminal_font(&self) -> &str {
        if self.config.terminal_font.trim().is_empty() {
            DEFAULT_MONO_FONT
        } else {
            self.config.terminal_font.trim()
        }
    }

    /// Root rem size in px so all GPUI `text_xs`/`text_sm`/`text_base` scale cleanly with UI font size.
    pub fn ui_rem_px(&self) -> f32 {
        (self.config.ui_font_size as f32) * (16.0 / DEFAULT_UI_FONT_SIZE as f32)
    }

    pub fn font_value(&self, target: FontTarget) -> &str {
        match target {
            FontTarget::Ui => self.config.ui_font.trim(),
            FontTarget::Code => self.config.code_font.trim(),
            FontTarget::Terminal => self.config.terminal_font.trim(),
        }
    }

    pub fn font_size(&self, target: FontTarget) -> u16 {
        match target {
            FontTarget::Ui => self.config.ui_font_size,
            FontTarget::Code => self.config.code_font_size,
            FontTarget::Terminal => self.config.terminal_font_size,
        }
    }

    pub fn is_font_customized(&self, target: FontTarget) -> bool {
        let (_, _, def) = target.size_bounds();
        !self.font_value(target).is_empty() || self.font_size(target) != def
    }

    pub fn set_font(&mut self, target: FontTarget, font: String) {
        let trimmed = font.trim().to_string();
        match target {
            FontTarget::Ui => self.config.ui_font = trimmed,
            FontTarget::Code => self.config.code_font = trimmed,
            FontTarget::Terminal => self.config.terminal_font = trimmed,
        }
        self.save();
    }

    pub fn adjust_font_size(&mut self, target: FontTarget, delta: i16) {
        let (min, max, _) = target.size_bounds();
        let cur = self.font_size(target) as i16;
        let next = (cur + delta).clamp(min as i16, max as i16) as u16;
        match target {
            FontTarget::Ui => self.config.ui_font_size = next,
            FontTarget::Code => self.config.code_font_size = next,
            FontTarget::Terminal => self.config.terminal_font_size = next,
        }
        self.save();
    }

    pub fn reset_font(&mut self, target: FontTarget) {
        let (_, _, def) = target.size_bounds();
        match target {
            FontTarget::Ui => {
                self.config.ui_font.clear();
                self.config.ui_font_size = def;
            }
            FontTarget::Code => {
                self.config.code_font.clear();
                self.config.code_font_size = def;
            }
            FontTarget::Terminal => {
                self.config.terminal_font.clear();
                self.config.terminal_font_size = def;
            }
        }
        self.save();
    }

    pub fn is_favorite_model(&self, provider_id: &str, model: &str) -> bool {
        let key = format!("{provider_id}::{model}");
        self.config.favorite_models.iter().any(|k| k == &key)
    }

    pub fn toggle_favorite_model(&mut self, provider_id: &str, model: &str) -> bool {
        let key = format!("{provider_id}::{model}");
        if let Some(pos) = self.config.favorite_models.iter().position(|k| k == &key) {
            self.config.favorite_models.remove(pos);
            self.save();
            false
        } else {
            self.config.favorite_models.push(key);
            self.save();
            true
        }
    }

    pub fn reset_typography(&mut self) {
        self.config.ui_font.clear();
        self.config.ui_font_size = DEFAULT_UI_FONT_SIZE;
        self.config.code_font.clear();
        self.config.code_font_size = DEFAULT_CODE_FONT_SIZE;
        self.config.terminal_font.clear();
        self.config.terminal_font_size = DEFAULT_TERMINAL_FONT_SIZE;
        self.save();
    }

    pub fn link_open_target(&self) -> LinkOpenTarget {
        self.config.link_open_target
    }

    pub fn set_link_open_target(&mut self, target: LinkOpenTarget) {
        self.config.link_open_target = target;
        self.save();
    }

    pub fn cmd_click_inverts_link_target(&self) -> bool {
        self.config.cmd_click_inverts_link_target
    }

    pub fn set_cmd_click_inverts_link_target(&mut self, enabled: bool) {
        self.config.cmd_click_inverts_link_target = enabled;
        self.save();
    }

    /// Resolve whether a web link click should open in the Side Panel or Default Browser,
    /// taking into account the user's preferred default and optional ⌘/Ctrl modifier inversion.
    pub fn resolve_link_target(&self, modifier_held: bool) -> LinkOpenTarget {
        let base = self.config.link_open_target;
        if modifier_held && self.config.cmd_click_inverts_link_target {
            base.inverted()
        } else {
            base
        }
    }

    pub fn working_expanded(&self) -> bool {
        self.config.working_expanded
    }

    pub fn set_working_expanded(&mut self, expanded: bool) {
        if self.config.working_expanded != expanded {
            self.config.working_expanded = expanded;
            self.save();
        }
    }

    /// Toggle pin state for a project while preserving exact pinned insertion order.
    pub fn toggle_project_pin(&mut self, project_id: &str) -> bool {
        if let Some(pos) = self
            .config
            .pinned_projects
            .iter()
            .position(|id| id == project_id)
        {
            self.config.pinned_projects.remove(pos);
            self.save();
            false
        } else {
            self.config.pinned_projects.push(project_id.to_string());
            self.save();
            true
        }
    }

    /// Record the most recent usage timestamp (ms) for a project so unpinned projects sort by MRU.
    pub fn touch_project_used(&mut self, project_id: &str, timestamp_ms: i64) {
        self.config
            .project_last_used
            .insert(project_id.to_string(), timestamp_ms);
        self.save();
    }

    /// Order projects for the New Session picker:
    /// 1. Pinned projects first, strictly in their pinned order (for stable `⌘1..⌘9` shortcuts).
    /// 2. Unpinned projects sorted by `project_last_used` descending (MRU), with active project
    ///    and original order as stable tie-breakers.
    pub fn ordered_projects<'a>(
        &self,
        projects: &'a [dive_proto::ProjectEntry],
        active_project_id: Option<&str>,
    ) -> Vec<(&'a dive_proto::ProjectEntry, bool)> {
        let mut out = Vec::with_capacity(projects.len());
        let mut used_ids = std::collections::HashSet::new();

        for pinned_id in &self.config.pinned_projects {
            if let Some(p) = projects.iter().find(|p| p.id == *pinned_id)
                && used_ids.insert(p.id.as_str())
            {
                out.push((p, true));
            }
        }

        let mut unpinned: Vec<(usize, &'a dive_proto::ProjectEntry)> = projects
            .iter()
            .enumerate()
            .filter(|(_, p)| !used_ids.contains(p.id.as_str()))
            .collect();
        unpinned.sort_by(|(idx_a, a), (idx_b, b)| {
            let ts_a = self
                .config
                .project_last_used
                .get(&a.id)
                .copied()
                .unwrap_or(0);
            let ts_b = self
                .config
                .project_last_used
                .get(&b.id)
                .copied()
                .unwrap_or(0);
            ts_b.cmp(&ts_a)
                .then_with(|| {
                    let act_a = active_project_id == Some(a.id.as_str());
                    let act_b = active_project_id == Some(b.id.as_str());
                    act_b.cmp(&act_a)
                })
                .then_with(|| idx_a.cmp(idx_b))
        });

        for (_, p) in unpinned {
            out.push((p, false));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_open_target_defaults_and_modifier_inversion() {
        // Legacy appearance.json without link fields must default to SidePanel + Cmd-invert ON.
        let legacy: AppearanceConfig =
            serde_json::from_str(r#"{"theme":"dive","mode":"dark"}"#).unwrap();
        assert_eq!(legacy.link_open_target, LinkOpenTarget::SidePanel);
        assert!(legacy.cmd_click_inverts_link_target);
        assert!(!legacy.working_expanded);

        let mut store = AppearanceStore {
            path: PathBuf::from("/tmp/dive-test-appearance-unused.json"),
            config: legacy,
        };
        assert_eq!(store.resolve_link_target(false), LinkOpenTarget::SidePanel);
        assert_eq!(
            store.resolve_link_target(true),
            LinkOpenTarget::DefaultBrowser
        );

        store.config.link_open_target = LinkOpenTarget::DefaultBrowser;
        assert_eq!(
            store.resolve_link_target(false),
            LinkOpenTarget::DefaultBrowser
        );
        assert_eq!(store.resolve_link_target(true), LinkOpenTarget::SidePanel);

        store.config.cmd_click_inverts_link_target = false;
        assert_eq!(
            store.resolve_link_target(true),
            LinkOpenTarget::DefaultBrowser
        );
    }

    #[test]
    fn ordered_projects_preserves_pin_order_and_sorts_unpinned_by_mru() {
        let projects = vec![
            dive_proto::ProjectEntry {
                id: "alpha".into(),
                name: "alpha".into(),
                path: "/tmp/alpha".into(),
            },
            dive_proto::ProjectEntry {
                id: "beta".into(),
                name: "beta".into(),
                path: "/tmp/beta".into(),
            },
            dive_proto::ProjectEntry {
                id: "gamma".into(),
                name: "gamma".into(),
                path: "/tmp/gamma".into(),
            },
            dive_proto::ProjectEntry {
                id: "delta".into(),
                name: "delta".into(),
                path: "/tmp/delta".into(),
            },
        ];

        let mut store = AppearanceStore {
            path: PathBuf::from("/tmp/dive-test-appearance-unused.json"),
            config: AppearanceConfig::default(),
        };

        // 1. Default (no pins): sorts by last-used descending, tie-broken by active then list order.
        store.config.project_last_used.insert("gamma".into(), 300);
        store.config.project_last_used.insert("alpha".into(), 100);
        let ids: Vec<&str> = store
            .ordered_projects(&projects, Some("delta"))
            .into_iter()
            .map(|(p, _)| p.id.as_str())
            .collect();
        assert_eq!(ids, vec!["gamma", "alpha", "delta", "beta"]);

        // 2. Pinning preserves exact pin order (delta first, then alpha), ignoring MRU timestamps.
        store.config.pinned_projects = vec!["delta".into(), "alpha".into()];
        store.config.project_last_used.insert("alpha".into(), 999);
        store.config.project_last_used.insert("beta".into(), 500);
        let ordered = store.ordered_projects(&projects, Some("gamma"));
        let pairs: Vec<(&str, bool)> = ordered
            .into_iter()
            .map(|(p, pinned)| (p.id.as_str(), pinned))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("delta", true),
                ("alpha", true),
                ("beta", false),
                ("gamma", false),
            ]
        );
    }
}
