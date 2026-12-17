# Nicord UX/UI & Design System Refactor Plan

**Goal:** Transform Nicord's native `eframe`/`egui` interface from cluttered, text-heavy cards into a clean, scannable, Radix-inspired component system with concise copy, consistent spacing/hierarchy, and zero loss of functionality.

**Architecture:**
- **Design System (`src/theme.rs`)**: Activate and unify soft-tinted tokens (`ACCENT_SOFT`, `DANGER_SOFT`, `INFO_SOFT`, `INFO_STRONG`) and add composable, headless-style primitives:
  - `help_tip(ui, text)`: compact `(?)` muted badge with `on_hover_text(text)` so secondary explanations live on hover instead of cluttering the layout.
  - `segmented_tabs(ui, &[(T, &str)], &mut T)`: clean pill/segmented tab bar (replacing ad-hoc `selectable_label` rows).
  - `card_title(ui, title)` / `card_title_with_tip(ui, title, tip)`: concise section title without redundant full-sentence descriptions.
  - `setting_toggle(ui, &mut bool, label, tip)`: clean checkbox row with optional hover tooltip.
- **Screen-by-Screen Declutter (`src/app/*.rs`)**:
  - **Sidebar (`dashboard.rs`)**: concise subtitle, clean nav, compact today counter (`{} / 300 tin đã gửi`), crisp `Dừng khẩn cấp` button.
  - **Dashboard (`dashboard.rs`)**: remove redundant `section_header` descriptions and duplicate `Lịch tới` lines; clean status chip + Start/Stop + mode summary; balanced 4-card metric row + 7-day timeline & week chart.
  - **Onboarding (`onboarding.rs`)**: concise ToS warning, clean mode picker cards, minimal form fields with hover tips.
  - **Builder (`builder.rs`)**: segmented tabs (`Tin nhắn` / `Bước & Lịch` / `Nâng cao`), concise labels, move long explanatory paragraphs into `help_tip`s, clean empty states.
  - **Destinations (`destinations.rs`)**: clean 2-column split, concise status chips, move quiet-window/cap/default-message hints into `help_tip`s.
  - **Logs (`logs.rs`)**: clean filter bar, concise row metadata, remove redundant helper text.
  - **Settings (`settings.rs`)**: clean grouped cards, `setting_toggle` + `help_tip` instead of walls of muted text, concise backup/retention labels.
- **Glyph Budget Compliance**: Only use characters guaranteed in the bundled Inter subset (`•`, `·`, `—`, `…`, ASCII `->`, `?`, `/`, `*`). Never introduce `→` or `✓`.

**Verification:**
- `cargo fmt --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test`
- `cargo check --release`
