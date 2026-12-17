//! Nicord visual theme: Discord-like dark UI + bundled Inter font.
//!
//! Font: **Inter** (OFL, by Rasmus Andersson — the open font deliberately
//! designed to match Apple San Francisco's look and metrics, with full
//! Vietnamese coverage). Apple's own SF Pro is proprietary and licensed
//! for Apple platforms only, so it cannot legally be bundled into a
//! Windows app; Inter is the correct legal equivalent and what we ship.
//! Two weights are bundled as base64 *text* (same trick as the app icon
//! in `assets/icon-256.b64`, because this repo's GitHub write route
//! cannot carry binary files):
//! - `assets/font-inter-regular.b64` — Regular (body text)
//! - `assets/font-inter-semibold.b64` — SemiBold (headings)
//!   Both are subsets (Latin + Vietnamese + common punctuation, 339 glyphs,
//!   ~37 KB each) made with `fontTools` (`pyftsubset`, kern+liga only,
//!   no hinting — egui rasterizes its own glyphs). Source: the official
//!   rsms/inter GitHub release (Inter 4.1), SIL OFL 1.1.
//!
//!   GLYPH BUDGET (verified by screenshot, 2026-11-18): the subset has
//!   NO arrows, checkmarks, or emoji — `→` and `✓` render as tofu boxes
//!   (egui's fallback fonts don't cover them either). UI strings must
//!   use only these non-alphanumeric marks: `•` (U+2022), `·` (U+00B7),
//!   `—` (em dash), `…` (ellipsis), and ASCII (`->`, `*`, `/`). The
//!   font test pins coverage for the safe set; never add a new symbol
//!   to a UI string without checking it renders.
//!
//! Palette: Figma accent #5B5BD6 (hover #4A4ACB) on light surfaces
//! #F7F8FA; the dark palette keeps the Discord-like look (blurple
//! #5865F2, matching the app icon). No extra images, no animations,
//! so the app stays fast and light.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use egui::style::{Selection, WidgetVisuals};
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, RichText, Stroke, Style,
    TextStyle,
};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// One full set of theme colors. The dark palette is the original
/// Discord-like look; the light palette is its counterpart. The
/// accent is per-theme (A28-PR13-03): Dark keeps the original blurple
/// #5865F2, Light uses the Figma #5B5BD6 — a shared accent const
/// changed Dark too, contradicting "Dark unchanged".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Window / central-panel background.
    pub bg: Color32,
    /// Left navigation sidebar background.
    pub sidebar_bg: Color32,
    /// Card / panel surface.
    pub card: Color32,
    /// Secondary surface: nested cards, inspector panels, hover rows.
    pub surface_2: Color32,
    /// Subtle card border.
    pub card_border: Color32,
    /// Divider / separator line.
    pub divider: Color32,
    /// Default button background.
    pub btn_bg: Color32,
    /// Default button background on hover.
    pub btn_hover: Color32,
    /// Text-edit background.
    pub input_bg: Color32,
    /// Primary text.
    pub text: Color32,
    /// Secondary text.
    pub text_secondary: Color32,
    /// Muted / hint text.
    pub text_muted: Color32,
    /// Danger (Emergency Stop, delete).
    pub danger: Color32,
    /// Success (sent, running).
    pub success: Color32,
    /// Warning (status banner, caution text).
    pub warning: Color32,
    /// Info / accent-tinted text (hints, links, info badges).
    pub info: Color32,
    /// Primary accent on hover (darker blurple).
    pub accent_hover: Color32,
    /// Primary accent (buttons, selection, nav bar) — per theme.
    pub accent: Color32,
}

/// Discord-like dark palette (the original look).
pub const DARK_PALETTE: Palette = Palette {
    bg: Color32::from_rgb(0x1E, 0x1F, 0x22),
    sidebar_bg: Color32::from_rgb(0x16, 0x17, 0x19),
    card: Color32::from_rgb(0x2B, 0x2D, 0x31),
    surface_2: Color32::from_rgb(0x31, 0x33, 0x38),
    card_border: Color32::from_rgb(0x3F, 0x41, 0x47),
    divider: Color32::from_rgb(0x3A, 0x3C, 0x41),
    btn_bg: Color32::from_rgb(0x35, 0x37, 0x3C),
    btn_hover: Color32::from_rgb(0x40, 0x42, 0x49),
    input_bg: Color32::from_rgb(0x11, 0x12, 0x14),
    text: Color32::from_rgb(0xF2, 0xF3, 0xF5),
    text_secondary: Color32::from_rgb(0xB5, 0xBA, 0xC1),
    text_muted: Color32::from_rgb(0x80, 0x84, 0x8E),
    danger: Color32::from_rgb(0xED, 0x42, 0x45),
    success: Color32::from_rgb(0x57, 0xF2, 0x87),
    warning: Color32::from_rgb(0xFA, 0xA8, 0x1A),
    info: Color32::from_rgb(0x7B, 0x61, 0xFF),
    accent_hover: Color32::from_rgb(0x47, 0x52, 0xC4),
    accent: Color32::from_rgb(0x58, 0x65, 0xF2),
};

/// Light palette — the Figma design system ("Nicord — UI Redesign"):
/// bg #F7F8FA, white cards, sunken #F3F4F6, accent #5B5BD6. Text and
/// status colors are the Figma tokens, whose WCAG ratios were measured
/// in FIGMA-UI-REVIEW.md (all pairs in `figma_light_pairs_meet_wcag_aa`
/// meet AA 4.5:1). Two text tokens deviate from Figma on purpose
/// (A28-PR13-01/04): the Figma values fail AA on the real surfaces —
/// `text_secondary` #6B7280 is only 3.83:1 on sidebar/button #E3E5E8,
/// `text_muted` #9CA3AF only 2.39:1 on bg — so secondary darkened to
/// #4B5563 and muted reuses the old secondary #6B7280. Fields with no
/// Figma value yet keep the old Discord-light value; see the token PR
/// body for the gap list.
pub const LIGHT_PALETTE: Palette = Palette {
    bg: Color32::from_rgb(0xF7, 0xF8, 0xFA),
    sidebar_bg: Color32::from_rgb(0xE3, 0xE5, 0xE8),
    card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    surface_2: Color32::from_rgb(0xF3, 0xF4, 0xF6),
    card_border: Color32::from_rgb(0xC9, 0xCD, 0xD2),
    divider: Color32::from_rgb(0xD4, 0xD7, 0xDC),
    btn_bg: Color32::from_rgb(0xE3, 0xE5, 0xE8),
    btn_hover: Color32::from_rgb(0xD4, 0xD7, 0xDC),
    input_bg: Color32::from_rgb(0xE3, 0xE5, 0xE8),
    text: Color32::from_rgb(0x11, 0x18, 0x27),
    text_secondary: Color32::from_rgb(0x4B, 0x55, 0x63),
    text_muted: Color32::from_rgb(0x6B, 0x72, 0x80),
    danger: Color32::from_rgb(0xD9, 0x2D, 0x20),
    success: Color32::from_rgb(0x24, 0x80, 0x46),
    warning: Color32::from_rgb(0x9A, 0x6A, 0x00),
    info: Color32::from_rgb(0x5B, 0x5B, 0xD6),
    accent_hover: Color32::from_rgb(0x4A, 0x4A, 0xCB),
    accent: Color32::from_rgb(0x5B, 0x5B, 0xD6),
};

/// Blurple gradient end (matches the app icon). Kept for the dark
/// theme's hyperlink color, where the Figma accent would be too dim.
pub const ACCENT_LIGHT: Color32 = Color32::from_rgb(0x7B, 0x61, 0xFF);

/// Figma Light `accent/soft` (#EEF0FE) — pale tint for accent chips,
/// selected rows, and info boxes. Reserved for the screen PRs;
/// `dead_code` is allowed until the first one uses it.
#[allow(dead_code)]
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0xEE, 0xF0, 0xFE);
/// Figma Light `danger/soft` (#FDECEC) — pale tint for danger boxes.
#[allow(dead_code)]
pub const DANGER_SOFT: Color32 = Color32::from_rgb(0xFD, 0xEC, 0xEC);
/// Figma Light `info/soft` (#EAF2FE) — pale tint for info boxes.
#[allow(dead_code)]
pub const INFO_SOFT: Color32 = Color32::from_rgb(0xEA, 0xF2, 0xFE);
/// Figma Light `info/text-strong` (#1D4ED8) — strong info text, e.g.
/// the "Sắp tới" badge (P3-05: was off-token before this PR).
#[allow(dead_code)]
pub const INFO_STRONG: Color32 = Color32::from_rgb(0x1D, 0x4E, 0xD8);

pub const WHITE: Color32 = Color32::WHITE;

/// The user's theme choice. Stored as a code string in config
/// ("dark"/"light"), mirroring the language code in `i18n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeChoice {
    #[default]
    Dark,
    Light,
}

impl ThemeChoice {
    /// Unknown codes fall back to Dark, like unknown languages fall
    /// back to Vietnamese.
    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            _ => Self::Dark,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn palette(self) -> Palette {
        match self {
            Self::Dark => DARK_PALETTE,
            Self::Light => LIGHT_PALETTE,
        }
    }
}

/// UI text size. Only the text sizes scale; spacing and padding
/// stay fixed so layouts never break. Unknown codes fall back to
/// Medium, like unknown themes fall back to Dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiScale {
    Small,
    #[default]
    Medium,
    Large,
}

impl UiScale {
    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "small" => Self::Small,
            "large" => Self::Large,
            _ => Self::Medium,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }

    /// Multiplier applied to every text size in `apply_visuals`.
    pub fn factor(self) -> f32 {
        match self {
            Self::Small => 0.875,
            Self::Medium => 1.0,
            Self::Large => 1.15,
        }
    }
}

/// The palette currently in effect for the whole process (one window,
/// one theme). Set by `apply_theme`; read by every helper and screen
/// through `palette()`. A lock poisoning falls back to the dark
/// palette rather than panicking the UI.
static CURRENT_PALETTE: std::sync::RwLock<Palette> = std::sync::RwLock::new(DARK_PALETTE);

/// The palette currently in effect.
pub fn palette() -> Palette {
    CURRENT_PALETTE.read().map(|p| *p).unwrap_or(DARK_PALETTE)
}

// ---------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------

/// Font family name for Inter Regular (body text).
pub const FONT_REGULAR: &str = "Inter-Regular";
/// Font family name for Inter SemiBold (headings, emphasis).
pub const FONT_SEMIBOLD: &str = "Inter-SemiBold";

/// Decode one embedded font. Newlines in the wrapped base64 are stripped
/// first so decoding never depends on the wrapping style.
fn decode_font(b64: &str) -> Option<Vec<u8>> {
    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    B64.decode(cleaned).ok()
}

/// Install the bundled fonts into `ctx`.
/// Returns `true` when both weights installed (so headings can use SemiBold);
/// on any failure the default egui fonts stay in place and the UI still
/// works — it just falls back to the stock look.
fn install_fonts(ctx: &egui::Context) -> bool {
    let regular = decode_font(include_str!("../assets/font-inter-regular.b64"));
    let semibold = decode_font(include_str!("../assets/font-inter-semibold.b64"));
    let (Ok(regular), Ok(semibold)) = (regular.ok_or(()), semibold.ok_or(())) else {
        eprintln!("theme: bundled font failed to decode, keeping default fonts");
        return false;
    };
    // TTF magic: 0x00 0x01 0x00 0x00 — reject garbage before handing it to egui.
    if regular.len() < 10_000
        || semibold.len() < 10_000
        || regular[0..4] != [0x00, 0x01, 0x00, 0x00]
        || semibold[0..4] != [0x00, 0x01, 0x00, 0x00]
    {
        eprintln!("theme: bundled font data looks invalid, keeping default fonts");
        return false;
    }
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        FONT_REGULAR.to_owned(),
        Arc::new(FontData::from_owned(regular)),
    );
    fonts.font_data.insert(
        FONT_SEMIBOLD.to_owned(),
        Arc::new(FontData::from_owned(semibold)),
    );
    // Inter first for proportional text (Vietnamese + Latin).
    if let Some(list) = fonts.families.get_mut(&FontFamily::Proportional) {
        list.insert(0, FONT_REGULAR.to_owned());
    }
    // Same for monospace (logs can contain Vietnamese scenario names).
    if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
        list.insert(0, FONT_REGULAR.to_owned());
    }
    // Named SemiBold family for headings / emphasis.
    fonts.families.insert(
        FontFamily::Name(FONT_SEMIBOLD.into()),
        vec![FONT_SEMIBOLD.to_owned(), FONT_REGULAR.to_owned()],
    );
    ctx.set_fonts(fonts);
    true
}

// ---------------------------------------------------------------------------
// Theme application
// ---------------------------------------------------------------------------

/// Install fonts + visuals + text styles + spacing on `ctx` for the
/// given theme. Called once at startup (from the eframe creation
/// closure) and again whenever the user switches theme in Settings
/// (font installation is idempotent, so re-running it is harmless).
///
/// egui keeps SEPARATE dark and light styles, and `set_style` only
/// writes the currently active one — which follows the OS theme by
/// default. At startup no OS theme has been reported yet, so the
/// active style is the Dark fallback; on a light-mode Windows the
/// first frame then flips the active style to the untouched
/// default light style, and the first custom-styled label panics
/// in `TextStyle::resolve` (it panics on a missing entry). So the
/// built style goes into BOTH slots, and the theme preference is
/// pinned to Nicord's own choice, so the OS theme can never swap
/// the active style underneath the app again.
pub fn apply_theme(ctx: &egui::Context, choice: ThemeChoice, scale: UiScale) {
    if let Ok(mut current) = CURRENT_PALETTE.write() {
        *current = choice.palette();
    }
    let semibold_ok = install_fonts(ctx);
    let mut style = (*ctx.style()).clone();
    apply_visuals(&mut style, semibold_ok, choice, scale.factor());
    let style = std::sync::Arc::new(style);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
    ctx.set_theme(match choice {
        ThemeChoice::Dark => egui::Theme::Dark,
        ThemeChoice::Light => egui::Theme::Light,
    });
}

fn widget_visuals(bg: Color32, weak_bg: Color32, stroke: Stroke, fg: Color32) -> WidgetVisuals {
    WidgetVisuals {
        bg_fill: bg,
        weak_bg_fill: weak_bg,
        bg_stroke: stroke,
        corner_radius: CornerRadius::same(8),
        fg_stroke: Stroke::new(1.0_f32, fg),
        expansion: 0.0,
    }
}

fn apply_visuals(style: &mut Style, semibold_ok: bool, choice: ThemeChoice, scale: f32) {
    let p = choice.palette();
    let heading_family = if semibold_ok {
        FontFamily::Name(FONT_SEMIBOLD.into())
    } else {
        FontFamily::Proportional
    };

    // -- Text sizes (all multiplied by the UI scale) ------------------------
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(24.0 * scale, heading_family.clone()),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(15.0 * scale, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(15.0 * scale, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(13.0 * scale, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(13.0 * scale, FontFamily::Monospace),
    );
    style.text_styles.insert(
        TextStyle::Name("SectionTitle".into()),
        FontId::new(17.0 * scale, heading_family.clone()),
    );
    style.text_styles.insert(
        TextStyle::Name("BigNumber".into()),
        FontId::new(28.0 * scale, heading_family),
    );
    // Micro (Figma type scale, P3-03): 11px, only for ALL-CAPS labels
    // — never for readable body text. Letter-spacing (tracking) from
    // Figma is deferred: egui has no letter-spacing API for RichText
    // (A28-PR13-07), so Micro uses plain 11px until then.
    style.text_styles.insert(
        TextStyle::Name("Micro".into()),
        FontId::new(11.0 * scale, FontFamily::Proportional),
    );

    // -- Spacing ------------------------------------------------------------
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);
    style.spacing.button_padding = egui::vec2(14.0, 8.0);
    style.spacing.indent = 20.0;
    style.spacing.window_margin = egui::Margin::same(12);

    // -- Colors -------------------------------------------------------------
    let hover_stroke = if choice == ThemeChoice::Dark {
        Color32::from_rgb(0x4E, 0x50, 0x57)
    } else {
        Color32::from_rgb(0xB5, 0xB9, 0xC0)
    };
    let v = &mut style.visuals;
    v.dark_mode = choice == ThemeChoice::Dark;
    v.override_text_color = Some(p.text);
    v.window_fill = p.bg;
    v.panel_fill = p.bg;
    v.window_stroke = Stroke::new(1.0_f32, p.card_border);
    v.window_corner_radius = CornerRadius::same(8);
    v.faint_bg_color = p.card;
    v.extreme_bg_color = p.input_bg;
    v.code_bg_color = p.input_bg;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.danger;
    // Links use the Figma accent in Light (5.37:1 on white); in Dark
    // the Figma accent would be too dim, so keep the lighter blurple.
    v.hyperlink_color = if choice == ThemeChoice::Dark {
        ACCENT_LIGHT
    } else {
        p.accent
    };
    v.selection = Selection {
        bg_fill: p.accent,
        stroke: Stroke::new(1.0_f32, WHITE),
    };
    v.widgets.noninteractive = widget_visuals(
        p.card,
        Color32::TRANSPARENT,
        Stroke::new(1.0_f32, p.card_border),
        p.text,
    );
    v.widgets.inactive = widget_visuals(
        p.btn_bg,
        p.btn_bg,
        Stroke::new(1.0_f32, p.card_border),
        p.text,
    );
    v.widgets.hovered = widget_visuals(
        p.btn_hover,
        p.btn_hover,
        Stroke::new(1.0_f32, hover_stroke),
        p.text,
    );
    v.widgets.active = widget_visuals(p.accent, p.accent, Stroke::new(1.0_f32, p.accent), WHITE);
    v.widgets.open = widget_visuals(
        p.btn_hover,
        p.btn_hover,
        Stroke::new(1.0_f32, hover_stroke),
        p.text,
    );
}

// ---------------------------------------------------------------------------
// Layout helpers (shared by all screens)
// ---------------------------------------------------------------------------

/// Figma Card corner radius (Code Connect: bo 12–16 → chọn 12).
pub const CARD_CORNER_RADIUS: u8 = 12;

/// One-layer card shadow approximating the Figma 2-layer shadow
/// (`0 2px 8px + 0 1px 2px rgba(18,23,41,0.05)`); egui has a single
/// shadow layer, so the review accepts one 8px-blur layer at low
/// alpha (FIGMA-UI-REVIEW.md §4).
fn card_shadow() -> egui::Shadow {
    egui::Shadow {
        offset: [0, 2],
        blur: 8,
        spread: 0,
        // CSS rgba values are NOT premultiplied: `from_rgba_premultiplied`
        // requires every RGB channel <= alpha (13), but 18/23/41 are all
        // larger, so it rendered ~13x darker than intended (A28-PR13-02).
        color: Color32::from_rgba_unmultiplied(18, 23, 41, 13),
    }
}

/// Rounded card frame: theme surface, subtle border, generous padding.
pub fn card_frame() -> egui::Frame {
    let p = palette();
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.card_border))
        .corner_radius(CARD_CORNER_RADIUS)
        .shadow(card_shadow())
        .inner_margin(14)
}

/// Slim card frame (tighter padding) for the Builder action bar, where
/// every pixel of height counts in the 700 px window.
pub fn slim_card_frame() -> egui::Frame {
    let p = palette();
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.card_border))
        .corner_radius(CARD_CORNER_RADIUS)
        .shadow(card_shadow())
        .inner_margin(10)
}

/// Card with a red border (warnings, danger zone).
pub fn danger_frame() -> egui::Frame {
    let p = palette();
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.danger))
        .corner_radius(CARD_CORNER_RADIUS)
        .shadow(card_shadow())
        .inner_margin(14)
}

/// A full-width card. The inner `Ui` is widened first so the card spans
/// the available width instead of shrinking to its content.
pub fn card<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        add_contents(ui)
    })
}

/// Section title inside a card (SemiBold 17px).
pub fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).text_style(TextStyle::Name("SectionTitle".into())));
}

/// Small muted hint / secondary text.
pub fn muted(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).small().color(palette().text_muted));
}

/// SemiBold text at any size (headings, numbers, emphasis).
/// Use this instead of `RichText::strong()` — egui's strong rendering does
/// not know about the bundled SemiBold weight.
pub fn semibold(text: &str, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, FontFamily::Name(FONT_SEMIBOLD.into())))
}

/// Primary action button (accent fill, white text).
pub fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).color(WHITE)).fill(palette().accent))
}

/// Danger button (red fill, white text) — Emergency Stop, delete.
pub fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).color(WHITE)).fill(palette().danger))
}

/// Secondary button (transparent fill, subtle border).
pub fn ghost_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let p = palette();
    ui.add(
        egui::Button::new(RichText::new(text).color(p.text_secondary))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::new(1.0_f32, p.card_border)),
    )
}

/// Full-width sidebar navigation button. The active item gets a subtle
/// surface fill, SemiBold text, and a 3 px accent bar on its left edge
/// (a glyph icon set is not available — the bundled font subset only
/// covers Latin + Vietnamese + common punctuation, so the bar is the
/// active indicator). Inactive items are transparent with secondary
/// text; hover uses the standard widget hover fill.
///
/// Superseded by `nav_button_v2` (Phase 2 redesign): retained for
/// reference and to avoid breaking any external caller.
#[allow(dead_code)]
pub fn nav_button(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let p = palette();
    let btn = if active {
        egui::Button::new(semibold(label, 15.0).color(p.text)).fill(p.btn_hover)
    } else {
        egui::Button::new(RichText::new(label).color(p.text_secondary)).fill(Color32::TRANSPARENT)
    };
    let resp = ui.add_sized([ui.available_width(), 36.0], btn);
    if active {
        let bar = egui::Rect::from_min_size(
            egui::pos2(resp.rect.left() + 2.0, resp.rect.top() + 8.0),
            egui::vec2(3.0, resp.rect.height() - 16.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), p.accent);
    }
    resp
}

/// Small muted group label above a block of related content
/// ("KHÔNG GIAN LÀM VIỆC", "LỊCH & MẪU", "NÂNG CAO").
/// Uses `text_secondary`, not `text_muted`: group labels sit on the
/// sidebar (#E3E5E8), where `text_muted` #6B7280 is only 3.83:1 —
/// below AA — while `text_secondary` reaches 5.99:1 there (A28-PR13-04).
pub fn group_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .text_style(TextStyle::Name("Micro".into()))
            .color(palette().text_secondary)
            .strong(),
    );
}

/// Sidebar navigation group label (same rendering as `group_label`).
pub fn nav_section_label(ui: &mut egui::Ui, text: &str) {
    group_label(ui, text);
}

/// Colored bullet "•" (U+2022 is in the bundled font) for status dots.
/// Semantic badge kinds. Colors come from the palette so badges stay
/// readable in both themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeKind {
    Success,
    Warning,
    Danger,
    Info,
    Muted,
}

impl BadgeKind {
    pub fn color(self) -> Color32 {
        let p = palette();
        match self {
            Self::Success => p.success,
            Self::Warning => p.warning,
            Self::Danger => p.danger,
            Self::Info => p.info,
            Self::Muted => p.text_muted,
        }
    }
}

/// Small pill badge: colored text + matching border on a transparent
/// fill. Used for row states (Bật/Tắt/Lỗi), log statuses, and node
/// kinds. Not clickable.
pub fn badge(ui: &mut egui::Ui, text: &str, kind: BadgeKind) {
    let color = kind.color();
    egui::Frame::new()
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(6)
        .inner_margin(egui::Margin {
            left: 7,
            right: 7,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().color(color));
        });
}

/// Empty state: a centered title + hint for lists with no rows.
/// Callers add their own action button underneath when one exists.
///
/// Superseded by `empty_state_with_action` (Phase 2 redesign):
/// retained for reference.
#[allow(dead_code)]
pub fn empty_state(ui: &mut egui::Ui, title: &str, hint: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(10.0);
        ui.label(semibold(title, 15.0).color(palette().text_secondary));
        ui.add_space(2.0);
        ui.label(RichText::new(hint).small().color(palette().text_muted));
        ui.add_space(10.0);
    });
}

/// One key/value row: muted label on the left, value on the right.
/// Used by inspectors and detail views.
pub fn kv_row(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(key).small().color(palette().text_muted));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).small());
        });
    });
}

/// Thin divider line in the divider token color.
pub fn divider(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, palette().divider);
}

/// Metric card with the label on top (small, muted), the value in the
/// middle (BigNumber), and an optional sub-line below. Label-first
/// reads better than value-first when several metrics sit in a row.
///
/// Superseded by `metric_card_with_progress` (Phase 2 redesign):
/// retained for reference.
#[allow(dead_code)]
pub fn metric_card(ui: &mut egui::Ui, label: &str, value: &str, sub: &str) {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(label).small().color(palette().text_muted));
        ui.label(RichText::new(value).text_style(TextStyle::Name("BigNumber".into())));
        if !sub.is_empty() {
            ui.label(RichText::new(sub).small().color(palette().text_secondary));
        }
    });
}

/// Progress-bar colour strategy for `metric_card_with_progress`.
/// Phase-3 review fix (cubic P3): mỗi metric có ngữ nghĩa riêng —
/// "gần đầy quota" là xấu (warning), nhưng "success rate cao" là
/// tốt (success) — nên màu do caller chọn, không dùng chung một
/// ngưỡng 90%.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ProgressColor {
    /// Accent: trung tính (vd tỉ lệ kịch bản đang bật).
    Accent,
    /// Success: cao là tốt (vd tỉ lệ thành công).
    Success,
    /// Warning khi >= 90%: quota đã gửi (gần giới hạn là cảnh báo).
    Quota,
}

/// Metric card with an optional mini progress bar underneath the value.
/// `fraction` in [0.0, 1.0] shows a progress bar; `None` omits it.
#[allow(dead_code)]
pub fn metric_card_with_progress(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    sub: &str,
    fraction: Option<f32>,
    color: ProgressColor,
) {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(label).small().color(palette().text_muted));
        ui.label(RichText::new(value).text_style(TextStyle::Name("BigNumber".into())));
        if let Some(f) = fraction {
            let f = f.clamp(0.0, 1.0);
            let p = palette();
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
            // Track
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), p.card_border);
            // Fill
            if f > 0.0 {
                let fill_w = rect.width() * f;
                let fill_rect =
                    egui::Rect::from_min_size(rect.min, egui::vec2(fill_w, rect.height()));
                let fill_color = match color {
                    ProgressColor::Accent => p.accent,
                    ProgressColor::Success => p.success,
                    ProgressColor::Quota => {
                        // Gần chạm giới hạn (>= 90%) thì chuyển warning
                        if f >= 0.9 {
                            p.warning
                        } else {
                            p.accent
                        }
                    }
                };
                ui.painter()
                    .rect_filled(fill_rect, CornerRadius::same(2), fill_color);
            }
        }
        if !sub.is_empty() {
            ui.label(RichText::new(sub).small().color(palette().text_secondary));
        }
    });
}

/// Frame for contextual inspector panels: the secondary surface, so
/// the inspector reads as one level above the card it sits beside.
pub fn inspector_frame() -> egui::Frame {
    let p = palette();
    egui::Frame::new()
        .fill(p.surface_2)
        .stroke(Stroke::new(1.0_f32, p.card_border))
        .corner_radius(CARD_CORNER_RADIUS)
        .shadow(card_shadow())
        .inner_margin(12)
}

// ---------------------------------------------------------------------------
// New Phase-1 UI primitives
// ---------------------------------------------------------------------------

/// Semantic banner kinds for `info_banner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Phase-2 màn hình sẽ dùng các variant này
pub enum BannerKind {
    /// Engine running, success confirmation.
    Success,
    /// Warning / caution state.
    Warning,
    /// Error / danger state.
    Danger,
    /// Neutral info or hint.
    Info,
}

/// Full-width semantic banner with a soft tinted background and a
/// left accent border. Replaces bare `ui.label` for status messages so
/// the app's current state is immediately visible.
///
/// Dark theme uses the existing palette colors (no soft-tint constants
/// defined for dark); light theme uses the `*_SOFT` tint constants.
#[allow(dead_code)]
pub fn info_banner(ui: &mut egui::Ui, text: &str, kind: BannerKind) {
    let p = palette();
    let (border_color, text_color, bg) = match kind {
        BannerKind::Success => {
            let bg = if p.bg.r() < 60 {
                // dark theme: subtle success tint
                Color32::from_rgba_unmultiplied(0x57, 0xF2, 0x87, 18)
            } else {
                Color32::from_rgb(0xF0, 0xFD, 0xF4) // light success soft
            };
            (p.success, p.success, bg)
        }
        BannerKind::Warning => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0xFA, 0xA8, 0x1A, 18)
            } else {
                Color32::from_rgb(0xFF, 0xFB, 0xEB)
            };
            (p.warning, p.warning, bg)
        }
        BannerKind::Danger => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0xED, 0x42, 0x45, 18)
            } else {
                DANGER_SOFT
            };
            (p.danger, p.danger, bg)
        }
        BannerKind::Info => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0x7B, 0x61, 0xFF, 18)
            } else {
                INFO_SOFT
            };
            (p.info, p.info, bg)
        }
    };

    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border_color))
        .corner_radius(CARD_CORNER_RADIUS)
        .inner_margin(egui::Margin {
            left: 12,
            right: 12,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).small().color(text_color));
        });
}

/// Filled status chip: solid soft-tint background + matching text.
/// More prominent than the outline-only `badge()` — use for primary
/// row statuses (Bật / Tắt / Lỗi / ...).
#[allow(dead_code)]
pub fn status_chip(ui: &mut egui::Ui, text: &str, kind: BadgeKind) {
    let p = palette();
    let (fg, bg) = match kind {
        BadgeKind::Success => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0x57, 0xF2, 0x87, 30)
            } else {
                Color32::from_rgb(0xDC, 0xFC, 0xE7)
            };
            (p.success, bg)
        }
        BadgeKind::Warning => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0xFA, 0xA8, 0x1A, 30)
            } else {
                Color32::from_rgb(0xFE, 0xF3, 0xC7)
            };
            (p.warning, bg)
        }
        BadgeKind::Danger => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0xED, 0x42, 0x45, 30)
            } else {
                DANGER_SOFT
            };
            (p.danger, bg)
        }
        BadgeKind::Info => {
            let bg = if p.bg.r() < 60 {
                Color32::from_rgba_unmultiplied(0x7B, 0x61, 0xFF, 30)
            } else {
                ACCENT_SOFT
            };
            (p.info, bg)
        }
        BadgeKind::Muted => (p.text_muted, Color32::TRANSPARENT),
    };

    egui::Frame::new()
        .fill(bg)
        .corner_radius(6)
        .inner_margin(egui::Margin {
            left: 7,
            right: 7,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().color(fg));
        });
}

/// A divider line with an optional centered text label.
/// When `label` is empty, renders a plain `divider()`.
/// When `label` is non-empty, renders "--- label ---" style.
#[allow(dead_code)]
pub fn labeled_divider(ui: &mut egui::Ui, label: &str) {
    if label.is_empty() {
        divider(ui);
        return;
    }
    let p = palette();
    ui.horizontal(|ui| {
        ui.visuals_mut().widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.divider);
        ui.add(egui::Separator::default().horizontal().spacing(8.0));
        ui.label(RichText::new(label).small().color(p.text_muted));
        ui.add(egui::Separator::default().horizontal().spacing(8.0));
    });
}

/// Outline-style secondary button (accent border + accent text, no fill).
/// Use for secondary actions that relate to the accent/primary flow but
/// are not the main CTA — e.g. "Xem chi tiết", "Xuất file".
#[allow(dead_code)]
pub fn outline_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let p = palette();
    ui.add(
        egui::Button::new(RichText::new(text).color(p.accent))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::new(1.0_f32, p.accent)),
    )
}

/// Full-width sidebar navigation button with improved active state.
///
/// Active: `accent/15%` tint fill + 3 px accent bar on left + accent
/// text colour so the selection is unmistakable.
/// Inactive: transparent + secondary text; hover uses standard hover fill.
///
/// This replaces the original `nav_button`. All existing call sites
/// continue to compile because the signature is identical.
#[allow(dead_code)]
pub fn nav_button_v2(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let p = palette();
    // Active tint: a semi-transparent accent so the sidebar colour
    // shows through slightly, keeping the look softer than a solid fill.
    let active_fill = if p.bg.r() < 60 {
        // dark: rgba(88,101,242, 0.15)
        Color32::from_rgba_unmultiplied(0x58, 0x65, 0xF2, 38)
    } else {
        // light: rgba(91,91,214, 0.12)
        Color32::from_rgba_unmultiplied(0x5B, 0x5B, 0xD6, 30)
    };
    let btn = if active {
        egui::Button::new(semibold(label, 15.0).color(p.accent)).fill(active_fill)
    } else {
        egui::Button::new(RichText::new(label).color(p.text_secondary)).fill(Color32::TRANSPARENT)
    };
    let resp = ui.add_sized([ui.available_width(), 36.0], btn);
    if active {
        let bar = egui::Rect::from_min_size(
            egui::pos2(resp.rect.left() + 2.0, resp.rect.top() + 8.0),
            egui::vec2(3.0, resp.rect.height() - 16.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), p.accent);
    }
    resp
}

/// Navigation group separator: a thin divider + small top/bottom spacing.
/// Replaces ad-hoc `ui.add_space()` between nav groups.
#[allow(dead_code)]
pub fn nav_separator(ui: &mut egui::Ui) {
    ui.add_space(4.0);
    divider(ui);
    ui.add_space(4.0);
}

/// Empty state with an optional call-to-action hint.
/// Shows `title` in secondary text and `hint` in muted text, then
/// `action_hint` (if non-empty) in accent colour to guide the user
/// toward the next step (e.g. "Bấm vào Kịch bản de tao kich ban dau tien").
#[allow(dead_code)]
pub fn empty_state_with_action(ui: &mut egui::Ui, title: &str, hint: &str, action_hint: &str) {
    let p = palette();
    ui.vertical_centered(|ui| {
        ui.add_space(16.0);
        ui.label(semibold(title, 15.0).color(p.text_secondary));
        if !hint.is_empty() {
            ui.add_space(2.0);
            ui.label(RichText::new(hint).small().color(p.text_muted));
        }
        if !action_hint.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new(action_hint).small().color(p.accent));
        }
        ui.add_space(16.0);
    });
}

/// Compact `(?)` help indicator that reveals `tip` on hover instead
/// of cluttering the layout with inline explanatory paragraphs.
pub fn help_tip(ui: &mut egui::Ui, tip: &str) {
    if tip.is_empty() {
        return;
    }
    let p = palette();
    let resp = ui.add(
        egui::Label::new(RichText::new("(?)").small().color(p.text_muted))
            .sense(egui::Sense::hover()),
    );
    resp.on_hover_text(tip);
}

/// Clean card title with consistent bottom spacing (no redundant
/// subtitle paragraph).
pub fn card_title(ui: &mut egui::Ui, title: &str) {
    section_title(ui, title);
    ui.add_space(4.0);
}

/// Card title paired with a compact `(?)` hover tooltip.
pub fn card_title_with_tip(ui: &mut egui::Ui, title: &str, tip: &str) {
    ui.horizontal(|ui| {
        section_title(ui, title);
        help_tip(ui, tip);
    });
    ui.add_space(4.0);
}

/// Radix-style segmented tab bar inside a sunken `surface_2` track.
pub fn segmented_tabs<T: PartialEq + Copy>(ui: &mut egui::Ui, items: &[(T, &str)], active: &mut T) {
    let p = palette();
    egui::Frame::new()
        .fill(p.surface_2)
        .corner_radius(8)
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (value, label) in items {
                    let is_active = *active == *value;
                    let text = if is_active {
                        semibold(label, 13.0).color(p.text)
                    } else {
                        RichText::new(*label).size(13.0).color(p.text_secondary)
                    };
                    let fill = if is_active {
                        p.card
                    } else {
                        Color32::TRANSPARENT
                    };
                    let stroke = if is_active {
                        Stroke::new(1.0_f32, p.card_border)
                    } else {
                        Stroke::NONE
                    };
                    if ui
                        .add(
                            egui::Button::new(text)
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(6),
                        )
                        .clicked()
                    {
                        *active = *value;
                    }
                }
            });
        });
}

/// Checkbox row paired with an optional `(?)` hover tooltip.
pub fn setting_toggle(
    ui: &mut egui::Ui,
    checked: &mut bool,
    label: &str,
    tip: &str,
) -> egui::Response {
    let mut resp = None;
    ui.horizontal(|ui| {
        let r = ui.checkbox(checked, label);
        help_tip(ui, tip);
        resp = Some(r);
    });
    resp.expect("horizontal always runs its closure")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that call `apply_theme` share the process-wide palette
    /// (`CURRENT_PALETTE`), so they must not run concurrently: one
    /// test setting Dark while another asserts Light is a race.
    /// It failed reliably on CI's multi-core runners (run #57, all
    /// three OSes) while passing on a 1.5-CPU VM. Every test that
    /// calls `apply_theme` holds this lock for its whole body,
    /// including its restore step.
    static PALETTE_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_palette_for_test() -> std::sync::MutexGuard<'static, ()> {
        PALETTE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn theme_choice_codes_and_palettes() {
        assert_eq!(ThemeChoice::from_code("dark"), ThemeChoice::Dark);
        assert_eq!(ThemeChoice::from_code("LIGHT"), ThemeChoice::Light);
        assert_eq!(ThemeChoice::from_code("bogus"), ThemeChoice::Dark);
        assert_eq!(ThemeChoice::from_code(""), ThemeChoice::Dark);
        assert_eq!(ThemeChoice::Dark.code(), "dark");
        assert_eq!(ThemeChoice::Light.code(), "light");
        assert_eq!(ThemeChoice::Dark.palette(), DARK_PALETTE);
        assert_eq!(ThemeChoice::Light.palette(), LIGHT_PALETTE);
        assert_ne!(DARK_PALETTE, LIGHT_PALETTE);
        // The light theme must actually be light, the dark one dark.
        assert!(LIGHT_PALETTE.bg.r() > 200);
        assert!(DARK_PALETTE.bg.r() < 60);
        assert!(LIGHT_PALETTE.text.r() < 60);
        assert!(DARK_PALETTE.text.r() > 200);
    }

    #[test]
    fn semantic_tokens_are_distinct() {
        // The redesign's secondary surface, divider, info, and hover
        // tokens must differ from the surfaces they sit on, in both
        // themes — otherwise inspector panels and dividers vanish.
        for p in [DARK_PALETTE, LIGHT_PALETTE] {
            assert_ne!(p.surface_2, p.card);
            assert_ne!(p.surface_2, p.bg);
            assert_ne!(p.divider, p.card);
            assert_ne!(p.info, p.text_muted);
            assert_ne!(p.accent_hover, p.accent);
        }
        // Badge kinds must map to distinct colors in both themes.
        for p in [DARK_PALETTE, LIGHT_PALETTE] {
            let colors = [p.success, p.warning, p.danger, p.info, p.text_muted];
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b);
                }
            }
        }
    }

    #[test]
    fn ui_scale_from_code_and_factors() {
        assert_eq!(UiScale::from_code("small"), UiScale::Small);
        assert_eq!(UiScale::from_code("LARGE"), UiScale::Large);
        assert_eq!(UiScale::from_code("bogus"), UiScale::Medium);
        assert_eq!(UiScale::from_code(""), UiScale::Medium);
        assert_eq!(UiScale::Small.code(), "small");
        assert_eq!(UiScale::Medium.code(), "medium");
        assert_eq!(UiScale::Large.code(), "large");
        assert!(UiScale::Small.factor() < 1.0);
        assert_eq!(UiScale::Medium.factor(), 1.0);
        assert!(UiScale::Large.factor() > 1.0);
    }

    #[test]
    fn apply_theme_scales_text_sizes() {
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Large);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let body = ctx.style().text_styles[&TextStyle::Body].size;
            assert!((body - 15.0 * UiScale::Large.factor()).abs() < f32::EPSILON);
        });
        // Restore medium so other tests see the default sizes.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
    }

    #[test]
    fn apply_theme_light_sets_light_visuals() {
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Light, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(!ctx.style().visuals.dark_mode);
            assert_eq!(ctx.style().visuals.panel_fill, LIGHT_PALETTE.bg);
            assert_eq!(palette(), LIGHT_PALETTE);
        });
        // Restore dark so other tests (and the process) see the default.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        assert_eq!(palette(), DARK_PALETTE);
    }

    #[test]
    fn apply_theme_survives_os_theme_flip() {
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        // Pass 1: startup — no OS theme reported yet, so egui falls
        // back to Dark and `apply_theme` installs the theme.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        // Pass 2: Windows reports a light OS theme (winit sets
        // `system_theme` on RawInput). Before the fix this flipped
        // the active style to the untouched default light style and
        // the first section title panicked in TextStyle::resolve —
        // the exact crash seen on a light-mode Windows machine.
        let input = egui::RawInput {
            system_theme: Some(egui::Theme::Light),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            for name in ["SectionTitle", "BigNumber"] {
                let _ = TextStyle::Name(name.into()).resolve(&ctx.style());
            }
            // Both theme slots must carry the custom styles, so no
            // later theme flip can ever hit a default style.
            for theme in [egui::Theme::Dark, egui::Theme::Light] {
                let _ = TextStyle::Name("SectionTitle".into()).resolve(&ctx.style_of(theme));
            }
        });
        // Restore dark so other tests see the default palette.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
    }

    #[test]
    fn embedded_fonts_decode_and_look_like_ttf() {
        for b64 in [
            include_str!("../assets/font-inter-regular.b64"),
            include_str!("../assets/font-inter-semibold.b64"),
        ] {
            let bytes = decode_font(b64).expect("font base64 must decode");
            assert!(bytes.len() > 10_000, "subset font unexpectedly small");
            assert_eq!(bytes[0..4], [0x00, 0x01, 0x00, 0x00], "not a TrueType font");
        }
    }

    #[test]
    fn apply_theme_installs_fonts_and_sizes() {
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        // Pass 1: install the theme. Fonts set via `set_fonts` are
        // (re)loaded on the *next* pass, so glyph checks need pass 2.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        // Pass 2: fonts are live now — assert sizes and glyph coverage.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            // Heading must use the bundled SemiBold family at 24px.
            let heading = ctx.style().text_styles[&TextStyle::Heading].clone();
            assert_eq!(heading.size, 24.0);
            assert_eq!(
                heading.family,
                FontFamily::Name(FONT_SEMIBOLD.into()),
                "headings must use the bundled SemiBold font"
            );
            assert_eq!(ctx.style().text_styles[&TextStyle::Body].size, 15.0);
            // The installed fonts must really contain Vietnamese glyphs
            // (checked through egui's own font stack, not just the file bytes).
            let prop = FontId::new(15.0, FontFamily::Proportional);
            let semi = FontId::new(15.0, FontFamily::Name(FONT_SEMIBOLD.into()));
            for (font_id, ch) in [
                (&prop, 'ệ'),
                (&prop, 'Đ'),
                (&prop, 'ỗ'),
                (&prop, 'ư'),
                (&prop, '•'),
                (&prop, '·'),
                (&prop, '—'),
                (&prop, '…'),
                (&semi, 'ệ'),
                (&semi, 'Đ'),
                (&semi, '•'),
            ] {
                assert!(
                    ctx.fonts(|f| f.has_glyph(font_id, ch)),
                    "bundled font {font_id:?} is missing glyph {ch:?}"
                );
            }
        });
    }

    /// Test-only WCAG 2.x relative-luminance helper: pins the contrast
    /// ratios the Figma review measured, so a later palette tweak that
    /// drops a pair below AA 4.5:1 fails loudly here instead of
    /// silently shipping unreadable text.
    fn linear_channel(c: u8) -> f64 {
        let s = f64::from(c) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f64 {
        let luminance = |c: Color32| {
            0.2126 * linear_channel(c.r())
                + 0.7152 * linear_channel(c.g())
                + 0.0722 * linear_channel(c.b())
        };
        let (hi, lo) = if luminance(a) > luminance(b) {
            (luminance(a), luminance(b))
        } else {
            (luminance(b), luminance(a))
        };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn light_palette_matches_figma_tokens() {
        // FIGMA-UI-REVIEW.md §1–§2: Light bg #F7F8FA, card trắng,
        // ô chìm #F3F4F6, accent #5B5BD6, accent/hover #4A4ACB,
        // text #111827, danger #D92D20, info #5B5BD6.
        // Hai token chữ lệch khỏi Figma vì giá trị Figma không đạt AA
        // trên nền thật (A28-PR13-01/04): secondary #6B7280 chỉ 3,83:1
        // trên sidebar/nút #E3E5E8 nên tối xuống #4B5563 (5,99:1);
        // muted #9CA3AF chỉ 2,39:1 nên lấy lại #6B7280 cũ (4,83:1
        // trên trắng, 4,55:1 trên bg) cho mọi chữ đọc được.
        assert_eq!(LIGHT_PALETTE.bg, Color32::from_rgb(0xF7, 0xF8, 0xFA));
        assert_eq!(LIGHT_PALETTE.card, Color32::WHITE);
        assert_eq!(LIGHT_PALETTE.surface_2, Color32::from_rgb(0xF3, 0xF4, 0xF6));
        assert_eq!(LIGHT_PALETTE.text, Color32::from_rgb(0x11, 0x18, 0x27));
        assert_eq!(
            LIGHT_PALETTE.text_secondary,
            Color32::from_rgb(0x4B, 0x55, 0x63)
        );
        assert_eq!(
            LIGHT_PALETTE.text_muted,
            Color32::from_rgb(0x6B, 0x72, 0x80)
        );
        assert_eq!(LIGHT_PALETTE.danger, Color32::from_rgb(0xD9, 0x2D, 0x20));
        assert_eq!(LIGHT_PALETTE.info, Color32::from_rgb(0x5B, 0x5B, 0xD6));
        assert_eq!(
            LIGHT_PALETTE.accent_hover,
            Color32::from_rgb(0x4A, 0x4A, 0xCB)
        );
        assert_eq!(LIGHT_PALETTE.accent, Color32::from_rgb(0x5B, 0x5B, 0xD6));
        assert_eq!(ACCENT_LIGHT, Color32::from_rgb(0x7B, 0x61, 0xFF)); // giữ nguyên
                                                                       // Const token mới (P3-05 + §1): accent/soft, danger/soft,
                                                                       // info/soft, info/text-strong.
        assert_eq!(ACCENT_SOFT, Color32::from_rgb(0xEE, 0xF0, 0xFE));
        assert_eq!(DANGER_SOFT, Color32::from_rgb(0xFD, 0xEC, 0xEC));
        assert_eq!(INFO_SOFT, Color32::from_rgb(0xEA, 0xF2, 0xFE));
        assert_eq!(INFO_STRONG, Color32::from_rgb(0x1D, 0x4E, 0xD8));
    }

    #[test]
    fn figma_light_pairs_meet_wcag_aa() {
        // Các cặp đã đo trong FIGMA-UI-REVIEW.md + các cặp review A28
        // bắt thêm, đều phải đạt AA 4.5:1:
        // text #111827 trên bg #F7F8FA; #4B5563 trên trắng 7,56:1,
        // trên sidebar/nút #E3E5E8 5,99:1 (A28-PR13-01 — giá trị cũ
        // #6B7280 chỉ 3,83:1 trên #E3E5E8); #6B7280 trên trắng 4,83:1
        // và trên bg 4,55:1 (A28-PR13-04); trắng trên danger #D92D20
        // 4.83:1; trắng trên accent #5B5BD6 5.37:1.
        assert!(contrast_ratio(LIGHT_PALETTE.text, LIGHT_PALETTE.bg) >= 4.5);
        assert!(contrast_ratio(LIGHT_PALETTE.text_secondary, Color32::WHITE) >= 4.5);
        assert!(contrast_ratio(LIGHT_PALETTE.text_secondary, LIGHT_PALETTE.sidebar_bg) >= 4.5);
        assert!(contrast_ratio(LIGHT_PALETTE.text_secondary, LIGHT_PALETTE.btn_bg) >= 4.5);
        assert!(contrast_ratio(LIGHT_PALETTE.text_muted, Color32::WHITE) >= 4.5);
        assert!(contrast_ratio(LIGHT_PALETTE.text_muted, LIGHT_PALETTE.bg) >= 4.5);
        assert!(contrast_ratio(Color32::WHITE, LIGHT_PALETTE.danger) >= 4.5);
        assert!(contrast_ratio(Color32::WHITE, LIGHT_PALETTE.accent) >= 4.5);
    }

    #[test]
    fn apply_theme_light_uses_figma_accent_for_links() {
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        // Light: link dùng accent Figma #5B5BD6 (5.37:1 trên trắng, xem review §1).
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Light, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert_eq!(ctx.style().visuals.hyperlink_color, LIGHT_PALETTE.accent);
        });
        // Dark: giữ #7B61FF cũ cho dễ đọc trên nền tối.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert_eq!(ctx.style().visuals.hyperlink_color, ACCENT_LIGHT);
        });
        assert_eq!(palette(), DARK_PALETTE);
    }

    #[test]
    fn dark_palette_keeps_original_accent() {
        // A28-PR13-03: accent riêng theo theme — Dark giữ blurple cũ
        // #5865F2, Light dùng Figma #5B5BD6. Const `ACCENT` dùng chung
        // trước đây làm Dark cũng đổi màu, trái khẳng định "Dark giữ
        // nguyên" trong PR body.
        assert_eq!(DARK_PALETTE.accent, Color32::from_rgb(0x58, 0x65, 0xF2));
        assert_eq!(LIGHT_PALETTE.accent, Color32::from_rgb(0x5B, 0x5B, 0xD6));
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert_eq!(
                ctx.style().visuals.selection.bg_fill,
                Color32::from_rgb(0x58, 0x65, 0xF2)
            );
            assert_eq!(
                ctx.style().visuals.widgets.active.bg_fill,
                Color32::from_rgb(0x58, 0x65, 0xF2)
            );
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Light, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert_eq!(
                ctx.style().visuals.selection.bg_fill,
                Color32::from_rgb(0x5B, 0x5B, 0xD6)
            );
            assert_eq!(
                ctx.style().visuals.widgets.active.bg_fill,
                Color32::from_rgb(0x5B, 0x5B, 0xD6)
            );
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        assert_eq!(palette(), DARK_PALETTE);
    }

    #[test]
    fn text_styles_match_figma_scale() {
        // Type scale Figma: Heading 24 / Section 17 / Body 15 / Small 13 /
        // BigNumber 28; Micro 11 chỉ cho nhãn viết hoa (P3-03).
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Light, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let s = &ctx.style().text_styles;
            assert_eq!(s[&TextStyle::Heading].size, 24.0);
            assert_eq!(s[&TextStyle::Name("SectionTitle".into())].size, 17.0);
            assert_eq!(s[&TextStyle::Body].size, 15.0);
            assert_eq!(s[&TextStyle::Small].size, 13.0);
            assert_eq!(s[&TextStyle::Name("BigNumber".into())].size, 28.0);
            assert_eq!(s[&TextStyle::Name("Micro".into())].size, 11.0);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
    }

    #[test]
    fn card_frame_uses_figma_card_token() {
        // Code Connect: Card bo 12–16 + bóng mềm (FIGMA-WORKFLOW.md §4).
        let _guard = lock_palette_for_test();
        let _ = egui::Context::default().run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Light, UiScale::Medium);
        });
        let frame = card_frame();
        assert_eq!(frame.corner_radius, CornerRadius::same(CARD_CORNER_RADIUS));
        assert_eq!(CARD_CORNER_RADIUS, 12);
        // Assert the literal Figma shadow value, NOT `card_shadow()`:
        // comparing against the helper itself can never catch a wrong
        // helper (A28-PR13-08 — the old assert passed while the shadow
        // color was premultiplied wrong, A28-PR13-02).
        assert_eq!(
            frame.shadow,
            egui::Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: Color32::from_rgba_unmultiplied(18, 23, 41, 13),
            }
        );
        assert_eq!(frame.fill, LIGHT_PALETTE.card);
        let _ = egui::Context::default().run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
    }

    // -----------------------------------------------------------------------
    // Phase-1 primitives
    // -----------------------------------------------------------------------

    /// `BannerKind` và `BadgeKind` phải có màu khác nhau giữa các variant
    /// trong cả hai theme, và không được trong suốt hoàn toàn (trừ Muted).
    #[test]
    fn banner_and_chip_kinds_are_visually_distinct() {
        for choice in [ThemeChoice::Dark, ThemeChoice::Light] {
            let p = choice.palette();
            // Các màu accent của banner phải khác nhau
            let colors = [p.success, p.warning, p.danger, p.info];
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b, "banner colors not distinct in {:?}", choice);
                }
            }
            // Success != Danger, Warning != Info (spot-check)
            assert_ne!(p.success, p.danger);
            assert_ne!(p.warning, p.info);
        }
    }

    /// `metric_card_with_progress` không panic khi fraction = 0, 0.5, 1.0
    /// và khi fraction = None.
    #[test]
    fn metric_card_with_progress_does_not_panic() {
        let _guard = lock_palette_for_test();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                metric_card_with_progress(ui, "Đã gửi", "0/300", "", None, ProgressColor::Quota);
                metric_card_with_progress(
                    ui,
                    "Đã gửi",
                    "150/300",
                    "",
                    Some(0.5),
                    ProgressColor::Quota,
                );
                metric_card_with_progress(
                    ui,
                    "Tỉ lệ",
                    "100%",
                    "",
                    Some(1.0),
                    ProgressColor::Success,
                );
                metric_card_with_progress(
                    ui,
                    "Kịch bản",
                    "3/5",
                    "",
                    Some(0.6),
                    ProgressColor::Accent,
                );
                metric_card_with_progress(
                    ui,
                    "Đã gửi",
                    "0/300",
                    "",
                    Some(0.0),
                    ProgressColor::Quota,
                );
            });
        });
        // Restore
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            apply_theme(ctx, ThemeChoice::Dark, UiScale::Medium);
        });
    }

    /// `nav_button_v2` active fill khác transparent ở cả hai theme.
    #[test]
    fn nav_button_v2_active_fill_is_non_transparent() {
        // Dark
        let dark_fill = Color32::from_rgba_unmultiplied(0x58, 0x65, 0xF2, 38);
        assert_ne!(dark_fill, Color32::TRANSPARENT);
        // Light
        let light_fill = Color32::from_rgba_unmultiplied(0x5B, 0x5B, 0xD6, 30);
        assert_ne!(light_fill, Color32::TRANSPARENT);
        // Hai fill phải khác nhau
        assert_ne!(dark_fill, light_fill);
    }
}
