//! The diff pane: diff rows rendered with the user's display settings.
//!
//! `Hunk`/`DiffLine` come from `lamina-core`; this module flattens them into
//! rows and paints line numbers, `+`/`-` backgrounds, word-level emphasis and
//! syntax colours. Every pane that shows a diff goes through [`diff_list`], so
//! the diff preferences in [`crate::settings`] (unified or side-by-side,
//! wrapping, syntax colours, visible whitespace, tab width and the code font)
//! apply everywhere at once.
//!
//! Each hunk is drawn as a card: the header row is its rounded top edge, the
//! line rows continue its sides and the hunk's last line closes it. The gap
//! above a card lives in the header row's top padding, so the list stays a
//! `uniform_list` of fixed-height rows.
//!
//! Nothing here reads git: the panes hand over rows and the [`DiffView`] they
//! came from.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, BorrowAppContext as _, Div, Font, Global, HighlightStyle, Hsla,
    InteractiveElement as _, IntoElement, ListAlignment, ListOffset, ListState, MouseButton,
    ParentElement, Pixels, ScrollHandle, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled, StyledText, UniformListScrollHandle, Window, canvas,
    div, list, point, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::Selectable as _;
use gpui_component::scroll::{Scrollbar, ScrollbarHandle as _};
#[cfg(test)]
use gpui_component::theme::Theme;
use lamina_core::diff::{
    DiffLine, Expansion, FileDiff, Gap, GapAction, LineKind, REVEAL_STEP, gap_view,
    within_expand_cap,
};
use lamina_core::highlight::{HighlightKind, LineHighlights};
use lamina_core::session::DiffView;
use lamina_core::text::display_width_with_tabs;

use crate::scrollbar::WithScrollbar as _;
use crate::settings::{DiffLayout, Settings};
use crate::style::{CODE_FONT_MAX, CODE_FONT_MIN, Design};

/// Height of one diff row at the default code font size.
pub const ROW_HEIGHT: f32 = 20.0;
const GUTTER_WIDTH: f32 = 46.0;
const PICK_WIDTH: f32 = 14.0;
const MARKER_WIDTH: f32 = 14.0;
/// How far a hunk card is inset from the pane's edges.
const CARD_INSET: f32 = 8.0;
/// The empty band above a card. It is drawn inside the hunk header row,
/// because every row of a `uniform_list` is the same fixed height.
const CARD_GAP: f32 = 8.0;

/// The card edges a drawn row draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowRole {
    /// The hunk header: the card's rounded top edge. The row also carries the
    /// gap above the card in its top padding.
    Header,
    /// A line row that continues the card's sides.
    Middle,
    /// The hunk's last line row: the card's bottom edge and rounded corners.
    Tail,
}

/// How a line that is longer than its column is shown.
#[derive(Clone, Copy)]
enum LineFit<'a> {
    /// The text breaks onto as many visual lines as it needs.
    Wrap,
    /// The text runs past the column's edge and is cut off there. Panes that
    /// have no shared horizontal scroll (the staging pane, stacked diffs) use
    /// this.
    Clip,
    /// The text sits in a strip that pans with every other row of the list.
    /// `key` tells the strips apart, because each one is its own scroll
    /// container.
    Pan { pan: &'a Pan, key: usize },
}

impl LineFit<'_> {
    fn wraps(self) -> bool {
        matches!(self, Self::Wrap)
    }

    /// The fit for one column of a side-by-side row; both columns pan
    /// together but need their own strip ids.
    fn side(self, side: Side) -> Self {
        match self {
            Self::Pan { pan, key } => Self::Pan {
                pan,
                key: key * 2 + usize::from(side == Side::New),
            },
            other => other,
        }
    }
}

/// The shared horizontal scroll of an unwrapped diff list.
#[derive(Clone)]
struct Pan {
    handle: ScrollHandle,
    /// How wide every strip's content is: the widest line in the diff, so a
    /// short line never clamps the shared offset.
    width: Pixels,
}

/// The role of a row in the unified stream.
///
/// Every hunk starts with its header, so a line row that is followed by
/// anything but another line row closes its card.
fn row_role(rows: &[Row], index: usize) -> Option<RowRole> {
    match rows.get(index)? {
        Row::HunkHeader { .. } => Some(RowRole::Header),
        // A gap bar and the lines revealed around it are outside the cards,
        // like the gap above a header.
        Row::Gap { .. } | Row::Context(_) => None,
        Row::Line(_) => Some(if matches!(rows.get(index + 1), Some(Row::Line(_))) {
            RowRole::Middle
        } else {
            RowRole::Tail
        }),
    }
}

/// The role of an item in the side-by-side stream, which pairs the same rows
/// into one list item per change row.
fn split_role(pairs: &[SplitRow], index: usize) -> Option<RowRole> {
    match pairs.get(index)? {
        SplitRow::Header { .. } => Some(RowRole::Header),
        SplitRow::Gap { .. } => None,
        SplitRow::Lines { .. } => Some(
            if matches!(pairs.get(index + 1), Some(SplitRow::Lines { .. })) {
                RowRole::Middle
            } else {
                RowRole::Tail
            },
        ),
    }
}

/// The old and new side of a side-by-side diff.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Old,
    New,
}

/// A flat row in the diff list. Hunk headers share the line height so an
/// unwrapped list can stay a `uniform_list`.
pub enum Row {
    HunkHeader {
        old_start: u32,
        old_len: u32,
        new_start: u32,
        new_len: u32,
    },
    Line(DiffLine),
    /// A context line revealed out of a gap. It is not part of a hunk card, so
    /// it is drawn without the card's edges.
    Context(DiffLine),
    /// The still-hidden part of a gap, drawn as a slim bar that offers to show
    /// more of it. `gap` indexes [`DiffView::gaps`].
    Gap {
        gap: usize,
        hidden: u32,
    },
}

/// What a gap bar's buttons do for one diff.
pub type GapHandler = Rc<dyn Fn(usize, GapAction, &mut Window, &mut App)>;

/// How much of a diff's hidden context is on screen, for one file of one diff.
///
/// A pane owns one and resets it when the selection changes, so every file
/// starts collapsed again. The rows are rebuilt from the diff the view already
/// holds: revealing context never runs the diff a second time.
#[derive(Clone, Default)]
pub struct DiffContext {
    expansion: Expansion,
    notice: Option<String>,
    /// Bumped whenever the rows the context describes change, so a rebuild
    /// that finishes late cannot replace a newer one.
    revision: u64,
}

/// Shown when a file is past the cap instead of building rows for all of it.
fn too_large() -> String {
    t!("diff.too_large").to_string()
}

impl DiffContext {
    /// Back to no revealed gap and no whole-file view.
    pub fn reset(&mut self) {
        let revision = self.next_revision();
        *self = Self {
            revision,
            ..Self::default()
        };
    }

    fn next_revision(&self) -> u64 {
        self.revision.wrapping_add(1)
    }

    /// Identifies the expansion a rebuild was started for.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_whole_file(&self) -> bool {
        self.expansion.is_whole_file()
    }

    /// The raw reveals, for a pane that builds its own rows.
    pub fn expansion(&self) -> &Expansion {
        &self.expansion
    }

    /// Why the last whole-file or reveal-all request was refused, if it was.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Applies one press on a gap bar; true when the rows must be rebuilt.
    pub fn expand(&mut self, gap: usize, action: GapAction, view: &DiffView) -> bool {
        self.expand_parts(gap, action, &view.gaps, &view.old_text, &view.new_text)
    }

    /// Applies one press on a gap bar from standalone diff parts.
    pub fn expand_parts(
        &mut self,
        gap: usize,
        action: GapAction,
        gaps: &[Gap],
        old_text: &str,
        new_text: &str,
    ) -> bool {
        let Some(run) = gaps.get(gap).filter(|gap| gap.len > 0) else {
            return false;
        };
        if action == GapAction::All && !within_expand_cap(old_text, new_text) {
            self.notice = Some(too_large());
            return false;
        }
        self.notice = None;
        self.expansion.expand(gap, action, run.len);
        self.revision = self.next_revision();
        true
    }

    /// Switches the whole-file view; true when the rows must be rebuilt.
    ///
    /// A file past the cap keeps its diff and shows [`Self::notice`] instead:
    /// building every row of a multi-megabyte file would stall a frame.
    pub fn toggle_whole_file(&mut self, view: &DiffView) -> bool {
        self.toggle_whole_file_parts(&view.old_text, &view.new_text)
    }

    /// Switches the whole-file view from standalone diff texts.
    pub fn toggle_whole_file_parts(&mut self, old_text: &str, new_text: &str) -> bool {
        if self.expansion.is_whole_file() {
            self.expansion.set_whole_file(false);
            self.notice = None;
            self.revision = self.next_revision();
            return true;
        }
        if !within_expand_cap(old_text, new_text) {
            self.notice = Some(too_large());
            return false;
        }
        self.expansion.set_whole_file(true);
        self.notice = None;
        self.revision = self.next_revision();
        true
    }

    /// The rows this expansion shows for `view`.
    pub fn rows(&self, view: &DiffView) -> Vec<Row> {
        self.rows_parts(&view.diff, &view.old_text, &view.new_text, &view.gaps)
    }

    /// The rows this expansion shows for standalone diff parts.
    pub fn rows_parts(
        &self,
        diff: &FileDiff,
        old_text: &str,
        new_text: &str,
        gaps: &[Gap],
    ) -> Vec<Row> {
        flatten_expanded(diff, old_text, new_text, gaps, &self.expansion)
    }
}

pub fn flatten(diff: &FileDiff) -> Vec<Row> {
    flatten_expanded(diff, "", "", &[], &Expansion::default())
}

/// The diff's rows with the expanded context of `expansion` filled in.
///
/// `gaps` is [`DiffView::gaps`]: one entry before each hunk and one after the
/// last one.
pub fn flatten_expanded(
    diff: &FileDiff,
    old: &str,
    new: &str,
    gaps: &[Gap],
    expansion: &Expansion,
) -> Vec<Row> {
    let mut rows = Vec::with_capacity(diff.hunks.iter().map(|h| h.lines.len() + 1).sum());
    for (index, hunk) in diff.hunks.iter().enumerate() {
        rows.extend(gap_rows(old, new, gaps.get(index), index, expansion));
        rows.push(Row::HunkHeader {
            old_start: hunk.old_start,
            old_len: hunk.old_len,
            new_start: hunk.new_start,
            new_len: hunk.new_len,
        });
        rows.extend(hunk.lines.iter().cloned().map(Row::Line));
    }
    rows.extend(gap_rows(
        old,
        new,
        gaps.get(diff.hunks.len()),
        diff.hunks.len(),
        expansion,
    ));
    rows
}

/// The rows one gap contributes: the lines revealed above the bar, the bar
/// itself when lines remain hidden, then the lines revealed below it.
pub fn gap_rows(
    old: &str,
    new: &str,
    gap: Option<&Gap>,
    index: usize,
    expansion: &Expansion,
) -> Vec<Row> {
    let Some(gap) = gap.filter(|gap| gap.len > 0) else {
        return Vec::new();
    };
    let view = gap_view(old, new, gap, expansion.reveal(index, gap.len));
    let mut rows = Vec::with_capacity(view.above.len() + view.below.len() + 1);
    rows.extend(view.above.into_iter().map(Row::Context));
    if view.hidden > 0 {
        rows.push(Row::Gap {
            gap: index,
            hidden: view.hidden,
        });
    }
    rows.extend(view.below.into_iter().map(Row::Context));
    rows
}

/// One row of a side-by-side diff: the row indices of its two sides, or the
/// row index of a hunk header that spans both columns.
///
/// A change block pairs its removed and added lines in order; the longer side's
/// extra lines have an empty counterpart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitRow {
    Header {
        row: usize,
    },
    Lines {
        old: Option<usize>,
        new: Option<usize>,
    },
    /// A gap bar, which spans both columns.
    Gap {
        row: usize,
    },
}

/// Aligns the unified row stream into side-by-side rows, one per hunk.
///
/// Side-by-side is shorter than the unified stream whenever a hunk removes
/// more lines than it adds or the other way round, so [`diff_list`] asks for
/// one list item per pair rather than per unified row.
fn split_rows(rows: &[Row]) -> Vec<SplitRow> {
    let mut out = Vec::with_capacity(rows.len());
    let mut removed = Vec::new();
    let mut added = Vec::new();

    for (index, row) in rows.iter().enumerate() {
        match row {
            Row::HunkHeader { .. } => {
                flush_block(&mut removed, &mut added, &mut out);
                out.push(SplitRow::Header { row: index });
            }
            Row::Gap { .. } => {
                flush_block(&mut removed, &mut added, &mut out);
                out.push(SplitRow::Gap { row: index });
            }
            Row::Line(line) => match line.kind {
                LineKind::Removed => removed.push(index),
                LineKind::Added => added.push(index),
                LineKind::Context => {
                    flush_block(&mut removed, &mut added, &mut out);
                    out.push(SplitRow::Lines {
                        old: Some(index),
                        new: Some(index),
                    });
                }
            },
            Row::Context(_) => {
                flush_block(&mut removed, &mut added, &mut out);
                out.push(SplitRow::Lines {
                    old: Some(index),
                    new: Some(index),
                });
            }
        }
    }
    flush_block(&mut removed, &mut added, &mut out);
    out
}

fn flush_block(removed: &mut Vec<usize>, added: &mut Vec<usize>, out: &mut Vec<SplitRow>) {
    for pair in 0..removed.len().max(added.len()) {
        out.push(SplitRow::Lines {
            old: removed.get(pair).copied(),
            new: added.get(pair).copied(),
        });
    }
    removed.clear();
    added.clear();
}

#[derive(Clone, Copy)]
pub struct DiffColors {
    pub text: Hsla,
    pub muted: Hsla,
    pub border: Hsla,
    /// The band behind an added or removed line.
    pub added: Hsla,
    pub removed: Hsla,
    /// The stronger band behind the changed words inside that line.
    pub emphasis_added: Hsla,
    pub emphasis_removed: Hsla,
    /// The band behind a hunk header.
    pub header: Hsla,
    /// Line numbers, and the marker column on context lines.
    pub gutter: Hsla,
    /// The `+` and `-` markers.
    pub marker_added: Hsla,
    pub marker_removed: Hsla,
    /// The `·` and `→` markers that reveal whitespace.
    pub whitespace: Hsla,
    /// Accent for the lines picked for a partial stage or discard.
    pub selection: Hsla,
    /// The overview ruler's marks. The line tints are too faint at two pixels,
    /// so the ruler uses the semantic addition and deletion colours, and the
    /// accent for a replacement.
    pub overview_added: Hsla,
    pub overview_removed: Hsla,
    pub overview_modified: Hsla,
    /// One colour per [`HighlightKind`], indexed by its discriminant.
    syntax: [Hsla; 16],
}

impl DiffColors {
    /// The diff's colours, from the app's design palette.
    ///
    /// Only the colour half of [`Design`] is read: the sizes and flags it also
    /// carries never reach a diff row, so the defaults are enough to resolve
    /// the light or dark table from `theme`. Panes that already hold a
    /// [`Design`] can call [`Self::from_design`] instead.
    #[cfg(test)]
    pub fn from_theme(theme: &Theme) -> Self {
        Self::from_design(&Design::new(theme, &Settings::default()))
    }

    pub fn from_design(design: &Design) -> Self {
        // The order matches the `HighlightKind` variants; a comment on the
        // first one alone would rot, so keep this list beside the enum's
        // definition.
        let syntax = [
            design.syntax(HighlightKind::Keyword),
            design.syntax(HighlightKind::String),
            design.syntax(HighlightKind::Comment),
            design.syntax(HighlightKind::Function),
            design.syntax(HighlightKind::Type),
            design.syntax(HighlightKind::Constant),
            design.syntax(HighlightKind::Number),
            design.syntax(HighlightKind::Variable),
            design.syntax(HighlightKind::Property),
            design.syntax(HighlightKind::Operator),
            design.syntax(HighlightKind::Punctuation),
            design.syntax(HighlightKind::Attribute),
            design.syntax(HighlightKind::Tag),
            design.syntax(HighlightKind::Label),
            design.syntax(HighlightKind::Escape),
            design.syntax(HighlightKind::Embedded),
        ];
        Self {
            text: design.text,
            muted: design.muted,
            border: design.border,
            added: design.diff_added_bg,
            removed: design.diff_removed_bg,
            emphasis_added: design.diff_added_word,
            emphasis_removed: design.diff_removed_word,
            header: design.diff_hunk_header,
            gutter: design.diff_gutter_fg,
            marker_added: design.add_text,
            marker_removed: design.remove_text,
            whitespace: design.diff_whitespace,
            selection: design.accent,
            overview_added: design.add_text,
            overview_removed: design.remove_text,
            overview_modified: design.accent,
            syntax,
        }
    }

    pub fn syntax(&self, kind: HighlightKind) -> Hsla {
        self.syntax[kind as usize]
    }
}

/// Decoration for one row of a diff that is also a staging surface.
#[derive(Clone, Copy, Default)]
pub struct RowOptions {
    /// `Some(picked)` for a changed line the user can select, `None` for
    /// context lines and hunk headers.
    pub pick: Option<bool>,
    /// Keeps context revealed out of a gap aligned with the hunk cards around
    /// it. The staging pane draws its rows flush and leaves this off.
    pub inset: bool,
}

/// The code font and diff display preferences, read once per frame.
///
/// Every pane builds one from [`Settings::get`] so a change reaches all of them
/// on the next frame; `fallback` is the theme's monospace family, used until
/// the user picks a code font.
#[derive(Clone)]
pub struct DiffStyle {
    mono: SharedString,
    font_size: f32,
    zoom: f32,
    tab_width: usize,
    split: bool,
    wrap: bool,
    syntax: bool,
    show_whitespace: bool,
}

impl DiffStyle {
    pub fn from_settings(cx: &App, fallback: &SharedString) -> Self {
        let settings = Settings::get(cx);
        let zoom = settings.appearance.zoom();
        let chosen = settings
            .appearance
            .code_font
            .as_deref()
            .map(str::trim)
            .filter(|font| !font.is_empty());
        Self {
            mono: chosen.map_or_else(
                || fallback.clone(),
                |font| SharedString::from(font.to_owned()),
            ),
            font_size: settings
                .appearance
                .code_font_size
                .clamp(CODE_FONT_MIN, CODE_FONT_MAX)
                * zoom,
            zoom,
            // The settings page offers 1–8 columns. A hand-edited file may ask
            // for more, and there is no reason to refuse it, so only zero (which
            // has no tab stop) is ruled out here.
            tab_width: usize::from(settings.appearance.tab_width.clamp(1, 16)),
            split: settings.diff.layout == DiffLayout::Split,
            wrap: settings.diff.wrap_lines,
            syntax: settings.diff.syntax_highlighting,
            show_whitespace: settings.diff.show_whitespace,
        }
    }

    /// One line per row, never wrapping.
    ///
    /// The staging pane keeps this: its rows are click targets into a
    /// [`FileDiff`], so a row has to stay the one diff line it shows.
    pub fn one_line_per_row(mut self) -> Self {
        self.split = false;
        self.wrap = false;
        self
    }

    /// Scales a 100%-zoom pixel measurement by the active window zoom.
    pub fn scale(&self, value: f32) -> f32 {
        value * self.zoom
    }

    /// A 100%-zoom measurement converted into zoomed GPUI pixels.
    pub fn px(&self, value: f32) -> gpui::Pixels {
        px(self.scale(value))
    }

    /// Row height for this font size and zoom. A list is only uniform if every
    /// row agrees, so panes with their own hunk headers (the staging pane) ask
    /// for this instead of using [`ROW_HEIGHT`] directly.
    pub fn row_height(&self) -> f32 {
        (self.font_size + self.scale(7.5)).max(self.scale(ROW_HEIGHT))
    }

    /// The code font, for a pane that draws rows of its own (the conflict view).
    pub fn mono(&self) -> &SharedString {
        &self.mono
    }

    /// The code font size, for a pane that draws rows of its own.
    pub fn font_size(&self) -> f32 {
        self.font_size
    }

    /// Whether syntax spans are painted, for a pane that builds its own runs.
    pub fn shows_syntax(&self) -> bool {
        self.syntax
    }

    /// What changes how a wrapped line breaks: the font, its size, the zoom,
    /// the tab width and whether whitespace markers take a tab's place. A list
    /// that cached wrapped heights has to measure again when any of them moves.
    fn fingerprint(&self) -> u64 {
        let mut hash = FNV_OFFSET;
        hash_bytes(&mut hash, self.mono.as_bytes());
        hash_bytes(&mut hash, &self.font_size.to_bits().to_le_bytes());
        hash_bytes(&mut hash, &self.zoom.to_bits().to_le_bytes());
        hash_bytes(&mut hash, &(self.tab_width as u64).to_le_bytes());
        hash_bytes(&mut hash, &[u8::from(self.show_whitespace)]);
        hash
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

/// One row of a diff, as the plain (unified) renderer draws it.
pub fn render_row_with(
    row: &Row,
    colors: &DiffColors,
    style: &DiffStyle,
    highlights: Option<&LineHighlights>,
    options: RowOptions,
) -> AnyElement {
    let highlights = if style.syntax { highlights } else { None };
    unified_row(row, colors, style, highlights, options, LineFit::Clip, None)
}

/// Syntax spans for the old and new sides of a rendered diff list.
#[derive(Clone)]
pub struct DiffHighlights {
    pub old: Arc<Vec<LineHighlights>>,
    pub new: Arc<Vec<LineHighlights>>,
}

impl DiffHighlights {
    pub fn from_view(view: &DiffView) -> Self {
        Self {
            old: Arc::clone(&view.old_highlights),
            new: Arc::clone(&view.new_highlights),
        }
    }
}

/// Renders a slice of diff rows for a stacked multi-file diff pane, honoring
/// split vs unified layout, wrapping, syntax highlighting, and gap actions.
///
/// `scope` namespaces gap-button element IDs so multiple stacked file sections
/// never collide on `("gap-above", gap)` etc.
pub(crate) fn render_stacked_rows(
    scope: usize,
    rows: &[Row],
    view: Option<&DiffView>,
    colors: &DiffColors,
    style: &DiffStyle,
    on_gap: Option<&GapHandler>,
) -> Vec<AnyElement> {
    let highlights = view.map(DiffHighlights::from_view);
    if style.split {
        let pairs = split_rows(rows);
        return pairs
            .iter()
            .enumerate()
            .map(|(index, pair)| {
                split_row_scoped(
                    Some(scope),
                    *pair,
                    rows,
                    colors,
                    style,
                    highlights.as_ref(),
                    stacked_fit(style),
                    split_role(&pairs, index),
                    on_gap,
                )
            })
            .collect();
    }
    rows.iter()
        .enumerate()
        .map(|(index, row)| match row {
            Row::Gap { gap, hidden } => {
                gap_bar_scoped(Some(scope), *gap, *hidden, colors, style, on_gap)
            }
            _ => {
                let spans = line_highlights(row, highlights.as_ref(), style.syntax);
                unified_row(
                    row,
                    colors,
                    style,
                    spans,
                    RowOptions {
                        inset: true,
                        ..RowOptions::default()
                    },
                    stacked_fit(style),
                    row_role(rows, index),
                )
            }
        })
        .collect()
}

/// Stacked file sections are plain children of one scrolling column, so
/// there is no shared horizontal scroll to pan them with.
fn stacked_fit(style: &DiffStyle) -> LineFit<'static> {
    if style.wrap {
        LineFit::Wrap
    } else {
        LineFit::Clip
    }
}

/// The diff pane's list of rows.
///
/// Unwrapped rows all share [`DiffStyle::row_height`], so they stay in the
/// caller's `uniform_list`. A wrapped row is as tall as its text needs, which
/// only gpui's general [`list`] can measure; that list keeps its own state per
/// pane here and remeasures when the rows, the width or the font change.
pub struct DiffList<'a> {
    pub id: &'static str,
    pub rows: Rc<Vec<Row>>,
    pub view: Option<Arc<DiffView>>,
    pub colors: DiffColors,
    pub mono: SharedString,
    pub scroll: &'a UniformListScrollHandle,
    /// Handles the buttons of the hidden-lines bars; a pane that has no
    /// expansion state (the synthetic benchmark) leaves it out.
    pub on_gap: Option<GapHandler>,
}

pub fn diff_list(list: DiffList<'_>, cx: &mut App) -> AnyElement {
    let DiffList {
        id,
        rows,
        view,
        colors,
        mono,
        scroll,
        on_gap,
    } = list;
    let highlights = view.as_deref().map(DiffHighlights::from_view);
    diff_list_with_highlights(id, rows, highlights, colors, mono, scroll, on_gap, cx)
}

#[allow(clippy::too_many_arguments)]
pub fn diff_list_with_highlights(
    id: &'static str,
    rows: Rc<Vec<Row>>,
    highlights: Option<DiffHighlights>,
    colors: DiffColors,
    mono: SharedString,
    scroll: &UniformListScrollHandle,
    on_gap: Option<GapHandler>,
    cx: &mut App,
) -> AnyElement {
    let style = DiffStyle::from_settings(cx, &mono);
    let (count, pairs) = list_items(&rows, style.split);
    let mut source = Rows {
        rows,
        pairs,
        highlights,
        colors,
        style,
        on_gap,
        pan: None,
    };

    if source.style.wrap {
        return wrapped_list(id, source, count, cx);
    }

    let (handle, columns) = pan_state(id, &source.rows, source.style.tab_width, cx);
    let width = pan_width(columns, code_advance(&source.style, cx), &source.style);
    // The strips' own bounds are the code viewport. They are known only after
    // layout, so this frame uses last frame's width and the probe below asks
    // for another frame when it has moved (first paint, resize, layout switch).
    let viewport = handle.bounds().size.width;
    let show_bar = overflows(width, viewport);
    let bar_colors = [
        Hsla::transparent_black(),
        source.colors.border,
        source.colors.muted,
    ];
    source.pan = Some(Pan {
        handle: handle.clone(),
        width,
    });

    let jump: RowJump = {
        let scroll = scroll.clone();
        Rc::new(move |row, window, _cx| {
            // Leave a couple of rows above the change, so it reads as a
            // destination rather than as something cut off by the top edge.
            scroll.scroll_to_item_strict_with_offset(
                row,
                ScrollStrategy::Top,
                OVERVIEW_SCROLL_MARGIN,
            );
            window.refresh();
        })
    };
    let viewport_height = scroll.viewport_bounds().size.height;
    let ruler = overview_ruler(id, &source, viewport_height, jump, cx);

    let mut list = uniform_list(id, count, move |range: Range<usize>, _window, _cx| {
        range
            .map(|index| source.element(index, false))
            .collect::<Vec<_>>()
    })
    .track_scroll(scroll);
    // A vertical wheel over a strip must still scroll the rows, and a
    // horizontal one must pan the strip rather than nudge the list.
    list.style().restrict_scroll_to_axis = Some(true);
    let probe_handle = handle.clone();
    let probe_scroll = scroll.clone();
    let probe_height = f32::from(viewport_height);

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(list.with_scrollbar(scroll).flex_1().min_h_0().child(ruler))
        .when(show_bar, |pane| {
            pane.child(crate::ui::h_scrollbar_tinted(
                gpui::ElementId::Name(format!("{id}-hscroll").into()),
                &handle,
                viewport,
                width,
                bar_colors,
            ))
        })
        .child(
            canvas(
                |_, _, _| (),
                move |_, (), window, cx| {
                    let now = probe_handle.bounds().size.width;
                    let height = f32::from(probe_scroll.viewport_bounds().size.height);
                    if (now - viewport).abs() > px(0.5) || (height - probe_height).abs() > 0.5 {
                        cx.notify(window.current_view());
                    }
                },
            )
            .absolute()
            .size_0(),
        )
        .into_any_element()
}

/// Trailing room after the widest line, so its last glyph is not flush with
/// the pane's edge once panned all the way.
const PAN_TAIL: f32 = 16.0;

/// The width every strip reserves: the widest line, measured in code cells.
fn pan_width(columns: usize, advance: Pixels, style: &DiffStyle) -> Pixels {
    advance * columns as f32 + style.px(PAN_TAIL)
}

/// Whether the widest line is wider than the strip that shows it. A viewport
/// that has not been laid out yet never shows the bar.
fn overflows(content: Pixels, viewport: Pixels) -> bool {
    viewport > px(0.0) && content > viewport + px(0.5)
}

/// The advance of one cell of the code font.
///
/// The text system caches the resolved face, so this is cheap enough to ask
/// for every frame; asking means a font or size change reaches the strips at
/// once.
fn code_advance(style: &DiffStyle, cx: &App) -> Pixels {
    let text = cx.text_system();
    let font = Font {
        family: style.mono.clone(),
        fallbacks: Some(crate::style::font_fallbacks()),
        ..Font::default()
    };
    let size = px(style.font_size);
    text.em_advance(text.resolve_font(&font), size)
        .unwrap_or(size * 0.6)
}

/// The widest drawn line of `rows`, in columns once tabs expand.
fn max_columns(rows: &[Row], tab_width: usize) -> usize {
    rows.iter()
        .filter_map(|row| match row {
            Row::Line(line) | Row::Context(line) => {
                Some(display_width_with_tabs(&line.content, tab_width))
            }
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// One horizontal scroll per pane, keyed like [`WrappedLists`].
///
/// The panes only hold a vertical handle, and measuring the widest line on
/// every frame would scale with the file, so the shared handle and the
/// measured width live here and are only refreshed when the diff changes.
#[derive(Default)]
struct PanLists(HashMap<&'static str, PanList>);

impl Global for PanLists {}

struct PanList {
    handle: ScrollHandle,
    content: u64,
    tab_width: usize,
    columns: usize,
}

impl PanList {
    fn new(rows: &[Row], content: u64, tab_width: usize) -> Self {
        Self {
            handle: ScrollHandle::new(),
            content,
            tab_width,
            columns: max_columns(rows, tab_width),
        }
    }

    /// Re-measures when the rows or the tab width change. Another diff starts
    /// at its left edge; a new tab width keeps the offset, since it is still
    /// the same text.
    fn sync(&mut self, rows: &[Row], content: u64, tab_width: usize) {
        if self.content == content && self.tab_width == tab_width {
            return;
        }
        if self.content != content {
            self.handle
                .set_offset(point(px(0.0), self.handle.offset().y));
        }
        self.content = content;
        self.tab_width = tab_width;
        self.columns = max_columns(rows, tab_width);
    }
}

fn pan_state(
    id: &'static str,
    rows: &[Row],
    tab_width: usize,
    cx: &mut App,
) -> (ScrollHandle, usize) {
    if !cx.has_global::<PanLists>() {
        cx.set_global(PanLists::default());
    }
    let content = rows_fingerprint(rows);
    cx.update_global::<PanLists, _>(|lists, _| {
        let entry = lists
            .0
            .entry(id)
            .or_insert_with(|| PanList::new(rows, content, tab_width));
        entry.sync(rows, content, tab_width);
        (entry.handle.clone(), entry.columns)
    })
}

/// The diff header's toggle for line wrapping.
///
/// The preference is global, so flipping it from any pane's header changes
/// every diff at once, just as the settings page does.
pub(crate) fn wrap_toggle(id: &'static str, cx: &App) -> crate::ui::UiButton {
    let active = Settings::get(cx).diff.wrap_lines;
    crate::ui::button(id, t!("diff.wrap").to_string())
        .size(crate::ui::ButtonSize::Tiny)
        .ghost()
        .selected(active)
        .tooltip(if active {
            t!("diff.wrap_disable").to_string()
        } else {
            t!("diff.wrap_enable").to_string()
        })
        .on_click(|_event, _window, cx| crate::settings::update(cx, toggle_wrap_lines))
}

fn toggle_wrap_lines(settings: &mut Settings) {
    settings.diff.wrap_lines = !settings.diff.wrap_lines;
}

/// Returns the list item indices of hunk headers for next/previous change
/// navigation, accounting for unified vs side-by-side pairing.
pub fn hunk_scroll_targets(rows: &[Row], cx: &App) -> Vec<usize> {
    if Settings::get(cx).diff.layout == DiffLayout::Split {
        split_rows(rows)
            .iter()
            .enumerate()
            .filter_map(|(index, pair)| matches!(pair, SplitRow::Header { .. }).then_some(index))
            .collect()
    } else {
        rows.iter()
            .enumerate()
            .filter_map(|(index, row)| matches!(row, Row::HunkHeader { .. }).then_some(index))
            .collect()
    }
}

/// The rows of one diff and everything they need to be drawn, shared by the
/// items of whichever list the layout asks for.
struct Rows {
    rows: Rc<Vec<Row>>,
    pairs: Option<Rc<[SplitRow]>>,
    highlights: Option<DiffHighlights>,
    colors: DiffColors,
    style: DiffStyle,
    on_gap: Option<GapHandler>,
    /// Set for an unwrapped list, whose long lines pan instead of being cut.
    pan: Option<Pan>,
}

impl Rows {
    fn element(&self, index: usize, wrap: bool) -> AnyElement {
        let Self {
            rows,
            pairs,
            highlights,
            colors,
            style,
            on_gap,
            pan,
        } = self;
        let fit = match pan {
            _ if wrap => LineFit::Wrap,
            Some(pan) => LineFit::Pan { pan, key: index },
            None => LineFit::Clip,
        };
        if let Some(pairs) = pairs.as_deref() {
            return match pairs.get(index) {
                Some(pair) => split_row(
                    *pair,
                    rows,
                    colors,
                    style,
                    highlights.as_ref(),
                    fit,
                    split_role(pairs, index),
                    on_gap.as_ref(),
                ),
                // The item count is the pairing's length, so this only happens
                // for an index from a stale count.
                None => div().h(px(style.row_height())).w_full().into_any_element(),
            };
        }

        let Some(row) = rows.get(index) else {
            return div().into_any_element();
        };
        if let Row::Gap { gap, hidden } = row {
            return gap_bar(*gap, *hidden, colors, style, on_gap.as_ref());
        }
        let spans = line_highlights(row, highlights.as_ref(), style.syntax);
        unified_row(
            row,
            colors,
            style,
            spans,
            RowOptions {
                inset: true,
                ..RowOptions::default()
            },
            fit,
            row_role(rows, index),
        )
    }
}

/// What one frame draws: the number of list items and, in side-by-side, the
/// pairing that maps each item to its two rows.
///
/// The item count is the number of drawn rows; using the unified count in
/// side-by-side mode leaves the list with blank rows at the end.
fn list_items(rows: &[Row], split: bool) -> (usize, Option<Rc<[SplitRow]>>) {
    if split {
        let pairs: Rc<[SplitRow]> = Rc::from(split_rows(rows));
        (pairs.len(), Some(pairs))
    } else {
        (rows.len(), None)
    }
}

/// What an overview-ruler mark stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkKind {
    Added,
    Removed,
    /// A removal and an addition in the same block: a replaced line.
    Modified,
}

impl MarkKind {
    /// Combines two touching changes. A block that both removes and adds text
    /// reads as a modification, whichever layout produced it.
    fn merge(self, other: Self) -> Self {
        if self == other { self } else { Self::Modified }
    }
}

/// One changed region of the diff, as a segment of the overview ruler.
#[derive(Debug, Clone, Copy)]
struct Mark {
    /// The first list item the change covers, used as the scroll target.
    row: usize,
    top: f32,
    height: f32,
    kind: MarkKind,
}

/// A mark is never shorter than this, so a one-line change still shows. Marks
/// that would overlap once padded are merged into one.
const MIN_MARK_HEIGHT: f32 = 2.0;

/// The change each list item stands for, in the order the list draws them.
///
/// Headers, context and the bars of collapsed regions are `None`; they still
/// count towards the total the marks are scaled against, because the scrollbar
/// scrolls them too.
fn overview_items(rows: &[Row], split: bool) -> Vec<Option<MarkKind>> {
    if split {
        split_rows(rows)
            .iter()
            .map(|pair| match pair {
                SplitRow::Lines { old, new } => {
                    let old = old
                        .and_then(|index| line_at(rows, index))
                        .map(|line| line.kind);
                    let new = new
                        .and_then(|index| line_at(rows, index))
                        .map(|line| line.kind);
                    match (old, new) {
                        (Some(LineKind::Removed), Some(LineKind::Added)) => {
                            Some(MarkKind::Modified)
                        }
                        (Some(LineKind::Removed), _) => Some(MarkKind::Removed),
                        (_, Some(LineKind::Added)) => Some(MarkKind::Added),
                        _ => None,
                    }
                }
                SplitRow::Header { .. } | SplitRow::Gap { .. } => None,
            })
            .collect()
    } else {
        rows.iter()
            .map(|row| match row {
                Row::Line(line) => match line.kind {
                    LineKind::Added => Some(MarkKind::Added),
                    LineKind::Removed => Some(MarkKind::Removed),
                    LineKind::Context => None,
                },
                Row::HunkHeader { .. } | Row::Gap { .. } | Row::Context(_) => None,
            })
            .collect()
    }
}

/// The overview ruler's marks for `rows`, scaled to a strip `height` pixels
/// tall.
///
/// Positions are proportional to the list item each change starts at, not to
/// its line number: a collapsed region occupies one placeholder row, and the
/// marks have to line up with what the scrollbar scrolls.
fn overview_marks(rows: &[Row], split: bool, height: f32) -> Vec<Mark> {
    if height <= 0.0 {
        return Vec::new();
    }
    let items = overview_items(rows, split);
    let total = items.len();
    if total == 0 {
        return Vec::new();
    }

    let mut marks: Vec<Mark> = Vec::new();
    let mut index = 0;
    while index < total {
        let Some(kind) = items[index] else {
            index += 1;
            continue;
        };
        let start = index;
        let mut kind = kind;
        index += 1;
        // Touching changes are one region already, before the minimum height
        // pushes their bars into each other.
        while index < total {
            match items[index] {
                Some(next) => {
                    kind = kind.merge(next);
                    index += 1;
                }
                None => break,
            }
        }
        push_mark(&mut marks, start, index, total, height, kind);
    }
    marks
}

/// Adds one change run to `marks`, padding it to [`MIN_MARK_HEIGHT`] and
/// merging it with the previous mark when the padding makes them overlap.
fn push_mark(
    marks: &mut Vec<Mark>,
    start: usize,
    end: usize,
    total: usize,
    height: f32,
    kind: MarkKind,
) {
    let top = start as f32 / total as f32 * height;
    let bottom = end as f32 / total as f32 * height;
    let mark_height = (bottom - top).max(MIN_MARK_HEIGHT).min(height);
    let top = top.min(height - mark_height).max(0.0);
    match marks.last_mut() {
        Some(last) if top <= last.top + last.height => {
            let bottom = (last.top + last.height).max(top + mark_height);
            last.height = bottom.min(height) - last.top;
            last.kind = last.kind.merge(kind);
        }
        _ => marks.push(Mark {
            row: start,
            top,
            height: mark_height,
            kind,
        }),
    }
}

/// Width of the overview ruler, and the gap it leaves to the scrollbar so a
/// click never lands on the thumb.
const OVERVIEW_WIDTH: f32 = 6.0;
const OVERVIEW_GAP: f32 = 2.0;
/// The smallest click target a mark gets, even though its bar is thinner.
const OVERVIEW_HIT: f32 = 8.0;
/// Rows left above a change that a mark's click scrolls to.
const OVERVIEW_SCROLL_MARGIN: usize = 2;

/// Scrolls the diff to a row when its mark is clicked.
type RowJump = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// The overview ruler's marks for one pane, rebuilt only when the rows or the
/// viewport height they describe change.
#[derive(Default)]
struct OverviewRulers(HashMap<&'static str, OverviewRuler>);

impl Global for OverviewRulers {}

struct OverviewRuler {
    content: u64,
    split: bool,
    height: f32,
    marks: Rc<Vec<Mark>>,
}

fn overview_marks_cached(
    id: &'static str,
    rows: &Rc<Vec<Row>>,
    split: bool,
    height: f32,
    cx: &mut App,
) -> Rc<Vec<Mark>> {
    if !cx.has_global::<OverviewRulers>() {
        cx.set_global(OverviewRulers::default());
    }
    let content = rows_fingerprint(rows);
    cx.update_global::<OverviewRulers, _>(|rulers, _| {
        let entry = rulers.0.entry(id).or_insert_with(|| OverviewRuler {
            content,
            split,
            height,
            marks: Rc::new(overview_marks(rows, split, height)),
        });
        let stale =
            entry.content != content || entry.split != split || (entry.height - height).abs() > 0.5;
        if stale {
            entry.content = content;
            entry.split = split;
            entry.height = height;
            entry.marks = Rc::new(overview_marks(rows, split, height));
        }
        Rc::clone(&entry.marks)
    })
}

fn mark_color(kind: MarkKind, colors: &DiffColors) -> Hsla {
    match kind {
        MarkKind::Added => colors.overview_added,
        MarkKind::Removed => colors.overview_removed,
        MarkKind::Modified => colors.overview_modified,
    }
}

/// A thin strip of change marks beside the diff's scrollbar.
///
/// It overlays the list rather than taking width from it, so switching the
/// ruler on never reflows the code. The strip stops short of the scrollbar's
/// track, which keeps the thumb free for dragging.
fn overview_ruler(
    id: &'static str,
    source: &Rows,
    height: Pixels,
    on_jump: RowJump,
    cx: &mut App,
) -> AnyElement {
    let height = f32::from(height);
    let marks = overview_marks_cached(id, &source.rows, source.style.split, height, cx);
    let colors = source.colors;
    let style = &source.style;
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .right(Scrollbar::width() + style.px(OVERVIEW_GAP))
        .w(style.px(OVERVIEW_WIDTH))
        .children(marks.iter().map(|mark| {
            let on_jump = Rc::clone(&on_jump);
            let row = mark.row;
            let hit_height = mark.height.max(style.scale(OVERVIEW_HIT)).min(height);
            let top = (mark.top + (mark.height - hit_height) / 2.0)
                .clamp(0.0, (height - hit_height).max(0.0));
            div()
                .id(gpui::ElementId::named_usize("overview-mark", row))
                .absolute()
                .left_0()
                .right_0()
                .top(px(top))
                .h(px(hit_height))
                .flex()
                .items_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    on_jump(row, window, cx)
                })
                .child(
                    div()
                        .w_full()
                        .h(px(mark.height))
                        .rounded_full()
                        .bg(mark_color(mark.kind, &colors)),
                )
        }))
        .into_any_element()
}

/// The wrapped diff as a [`list`], which measures each row and only lays out
/// the ones near the viewport.
fn wrapped_list(id: &'static str, rows: Rows, count: usize, cx: &mut App) -> AnyElement {
    let state = wrapped_state(
        id,
        count,
        rows_fingerprint(&rows.rows),
        rows.style.fingerprint(),
        &rows.style,
        cx,
    );

    // `list` is the scroll container itself and has no children, so the
    // overlay scrollbar goes beside it in a positioned container rather than
    // through [`WithScrollbar`], which takes a `uniform_list` handle.
    let jump: RowJump = {
        let state = state.clone();
        Rc::new(move |row, window, _cx| {
            // A measured list has no item offset, so start a couple of rows
            // above the change to leave the same breathing room.
            state.scroll_to(ListOffset {
                item_ix: row.saturating_sub(OVERVIEW_SCROLL_MARGIN),
                offset_in_item: px(0.0),
            });
            window.refresh();
        })
    };
    let viewport_height = state.viewport_bounds().size.height;
    let ruler = overview_ruler(id, &rows, viewport_height, jump, cx);
    let probe_state = state.clone();
    let probe_height = f32::from(viewport_height);
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(
            list(state.clone(), move |index, _window, _cx| {
                rows.element(index, true)
            })
            .size_full(),
        )
        .child(Scrollbar::vertical(&state).id(id))
        .child(ruler)
        // The marks need the viewport's height, which only layout knows, so
        // ask for one more frame when it changed (first paint, resize).
        .child(
            canvas(
                |_, _, _| (),
                move |_, (), window, cx| {
                    let now = f32::from(probe_state.viewport_bounds().size.height);
                    if (now - probe_height).abs() > 0.5 {
                        cx.notify(window.current_view());
                    }
                },
            )
            .absolute()
            .size_0(),
        )
        .into_any_element()
}

/// One wrapped list per pane.
///
/// The panes hold a `UniformListScrollHandle`, which a measured list cannot
/// use, so the wrapped list's state lives here, keyed by the pane's list id.
#[derive(Default)]
struct WrappedLists(HashMap<&'static str, WrappedList>);

impl Global for WrappedLists {}

struct WrappedList {
    state: ListState,
    /// The item count the state was built for; a layout change makes it stale.
    items: usize,
    /// Unwrapped row height the state was built for; a zoom/font change makes
    /// unmeasured rows stale.
    row_height: f32,
    /// Fingerprints of the rows and of the style the cached heights belong to.
    content: u64,
    style: u64,
}

impl WrappedList {
    fn new(items: usize, content: u64, style: u64, row_height: f32) -> Self {
        let state = ListState::new(items, ListAlignment::Top, px(WRAP_OVERDRAW))
            .with_uniform_item_height(px(row_height));
        Self {
            state,
            items,
            row_height,
            content,
            style,
        }
    }

    /// Brings the state up to date with this frame.
    ///
    /// gpui only re-measures the rows it paints, so a row that is off screen
    /// keeps the height it had when it was last seen. New rows, another font
    /// or another tab width therefore invalidate every cached height, while
    /// the scroll position the user had stays put.
    fn sync(&mut self, items: usize, content: u64, style: u64, row_height: f32) {
        if self.items != items || (self.row_height - row_height).abs() > f32::EPSILON {
            let top = self.state.logical_scroll_top();
            self.state.reset_with_uniform_height(items, px(row_height));
            self.items = items;
            self.row_height = row_height;
            self.state.scroll_to(ListOffset {
                item_ix: top.item_ix.min(items),
                offset_in_item: top.offset_in_item,
            });
        }
        if self.content != content || self.style != style {
            self.content = content;
            self.style = style;
            self.state.remeasure();
        }
    }
}

fn wrapped_state(
    id: &'static str,
    items: usize,
    content: u64,
    style: u64,
    diff_style: &DiffStyle,
    cx: &mut App,
) -> ListState {
    if !cx.has_global::<WrappedLists>() {
        cx.set_global(WrappedLists::default());
    }
    cx.update_global::<WrappedLists, _>(|lists, _| {
        let entry = lists
            .0
            .entry(id)
            .or_insert_with(|| WrappedList::new(items, content, style, diff_style.row_height()));
        entry.sync(items, content, style, diff_style.row_height());
        entry.state.clone()
    })
}

/// How far past the viewport the wrapped list measures rows, so scrolling does
/// not reveal an unmeasured row at the edge.
const WRAP_OVERDRAW: f32 = 240.0;

/// How many rows apart the wrapped list samples a diff to tell it apart from
/// the one it measured before; a prime keeps the sample off hunk boundaries.
const FINGERPRINT_STEP: usize = 61;

/// A cheap identity for the rows behind a wrapped list.
///
/// The state has to know when its cached heights describe another diff. Hashing
/// every line per frame would cost more than it saves, so the row count, a
/// sample of the rows and the last row are enough to see a change.
fn rows_fingerprint(rows: &[Row]) -> u64 {
    let mut hash = FNV_OFFSET;
    hash_bytes(&mut hash, &(rows.len() as u64).to_le_bytes());
    for row in rows.iter().step_by(FINGERPRINT_STEP) {
        hash_row(&mut hash, row);
    }
    if let Some(last) = rows.last() {
        hash_row(&mut hash, last);
    }
    hash
}

fn hash_row(hash: &mut u64, row: &Row) {
    match row {
        Row::HunkHeader {
            old_start,
            old_len,
            new_start,
            new_len,
        } => {
            for number in [*old_start, *old_len, *new_start, *new_len] {
                hash_bytes(hash, &number.to_le_bytes());
            }
        }
        Row::Line(line) | Row::Context(line) => {
            hash_bytes(hash, &[row_kind(line.kind)]);
            hash_bytes(hash, &(line.content.len() as u64).to_le_bytes());
            // A long line's tail rarely decides whether two diffs differ, and
            // hashing it in full would make the fingerprint scale with the file.
            let bytes = line.content.as_bytes();
            hash_bytes(hash, &bytes[..bytes.len().min(48)]);
        }
        Row::Gap { gap, hidden } => {
            hash_bytes(hash, &(*gap as u64).to_le_bytes());
            hash_bytes(hash, &hidden.to_le_bytes());
        }
    }
}

fn row_kind(kind: LineKind) -> u8 {
    match kind {
        LineKind::Context => 0,
        LineKind::Added => 1,
        LineKind::Removed => 2,
    }
}

/// The syntax spans of the line a row shows, from the highlights that produced it.
fn line_highlights<'a>(
    row: &Row,
    highlights: Option<&'a DiffHighlights>,
    syntax: bool,
) -> Option<&'a LineHighlights> {
    let highlights = highlights.filter(|_| syntax)?;
    let (Row::Line(line) | Row::Context(line)) = row else {
        return None;
    };
    let (spans, number) = match line.kind {
        LineKind::Removed => (&highlights.old, line.old_lineno),
        LineKind::Added => (&highlights.new, line.new_lineno),
        LineKind::Context => (&highlights.new, line.new_lineno.or(line.old_lineno)),
    };
    spans.get(number?.checked_sub(1)? as usize)
}

fn side_highlights<'a>(
    highlights: Option<&'a DiffHighlights>,
    side: Side,
    line: &DiffLine,
    syntax: bool,
) -> Option<&'a LineHighlights> {
    let highlights = highlights.filter(|_| syntax)?;
    let (spans, number) = match side {
        Side::Old => (&highlights.old, line.old_lineno),
        Side::New => (&highlights.new, line.new_lineno),
    };
    spans.get(number?.checked_sub(1)? as usize)
}

fn unified_row(
    row: &Row,
    colors: &DiffColors,
    style: &DiffStyle,
    highlights: Option<&LineHighlights>,
    options: RowOptions,
    fit: LineFit<'_>,
    role: Option<RowRole>,
) -> AnyElement {
    let wrap = fit.wraps();
    match row {
        Row::HunkHeader {
            old_start,
            old_len,
            new_start,
            new_len,
        } => hunk_header((*old_start, *old_len, *new_start, *new_len), colors, style),
        Row::Gap { gap, hidden } => gap_bar(*gap, *hidden, colors, style, None),
        Row::Line(line) | Row::Context(line) => {
            let picked = options.pick == Some(true);
            let mut outer = div()
                .flex()
                .min_h(px(style.row_height()))
                .w_full()
                .font_family(style.mono.clone())
                .text_size(px(style.font_size))
                .text_color(colors.text);
            // Context revealed out of a gap has no card, but it sits among the
            // cards and must keep their gutter alignment.
            if role.is_some() || (options.inset && matches!(row, Row::Context(_))) {
                outer = outer.pl(style.px(CARD_INSET)).pr(style.px(CARD_INSET));
            }
            outer = if wrap {
                outer.items_start()
            } else {
                outer.items_center().h(px(style.row_height()))
            };

            // The tint and the gutters live in this box, inside the card's
            // border. Without a role (the staging pane) it is the whole row.
            let mut body = div().flex().flex_1().min_w_0().w_full().overflow_hidden();
            body = if wrap {
                body.items_start().min_h(px(style.row_height()))
            } else {
                body.items_center().h_full()
            };

            match role {
                Some(role) => {
                    body = body.border_l_1().border_r_1().border_color(colors.border);
                    if role == RowRole::Tail {
                        body = body.border_b_1().rounded_b_sm();
                    }
                    // The pick accent stays inside the card so the card's own
                    // left border runs unbroken along the hunk.
                    body = body.child(div().flex_none().w(px(2.0)).self_stretch().bg(if picked {
                        colors.selection
                    } else {
                        Hsla::transparent_black()
                    }));
                }
                None => {
                    body = body.border_l_2().border_color(if picked {
                        colors.selection
                    } else {
                        Hsla::transparent_black()
                    });
                }
            }

            if let Some(background) = line_background(line, colors) {
                body = body.bg(background);
            } else if picked {
                body = body.bg(colors.selection.opacity(0.14));
            }

            outer
                .child(
                    body.child(
                        div()
                            .w(style.px(PICK_WIDTH))
                            .flex_none()
                            .text_size(style.px(10.0))
                            .text_color(colors.selection)
                            .child(if picked { "✓" } else { "" }),
                    )
                    .child(gutter(line.old_lineno, colors, style))
                    .child(gutter(line.new_lineno, colors, style))
                    .child(
                        div()
                            .w(style.px(MARKER_WIDTH))
                            .flex_none()
                            .text_color(marker_color(Some(line.kind), colors))
                            .child(marker(line.kind)),
                    )
                    .child(line_content(line, colors, style, highlights, fit)),
                )
                .into_any_element()
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "one call per side-by-side item; a struct would only rename the fields"
)]
fn split_row(
    pair: SplitRow,
    rows: &[Row],
    colors: &DiffColors,
    style: &DiffStyle,
    highlights: Option<&DiffHighlights>,
    fit: LineFit<'_>,
    role: Option<RowRole>,
    on_gap: Option<&GapHandler>,
) -> AnyElement {
    split_row_scoped(
        None, pair, rows, colors, style, highlights, fit, role, on_gap,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "one call per side-by-side item; a struct would only rename the fields"
)]
fn split_row_scoped(
    scope: Option<usize>,
    pair: SplitRow,
    rows: &[Row],
    colors: &DiffColors,
    style: &DiffStyle,
    highlights: Option<&DiffHighlights>,
    fit: LineFit<'_>,
    role: Option<RowRole>,
    on_gap: Option<&GapHandler>,
) -> AnyElement {
    let wrap = fit.wraps();
    match pair {
        SplitRow::Header { row } => match rows.get(row) {
            Some(Row::HunkHeader {
                old_start,
                old_len,
                new_start,
                new_len,
            }) => hunk_header((*old_start, *old_len, *new_start, *new_len), colors, style),
            _ => div().into_any_element(),
        },
        SplitRow::Gap { row } => match rows.get(row) {
            Some(Row::Gap { gap, hidden }) => {
                gap_bar_scoped(scope, *gap, *hidden, colors, style, on_gap)
            }
            _ => div().into_any_element(),
        },
        SplitRow::Lines { old, new } => {
            let old_line = old.and_then(|index| line_at(rows, index));
            let new_line = new.and_then(|index| line_at(rows, index));
            let old_highlights = old_line
                .and_then(|line| side_highlights(highlights, Side::Old, line, style.syntax));
            let new_highlights = new_line
                .and_then(|line| side_highlights(highlights, Side::New, line, style.syntax));
            let tail = role == Some(RowRole::Tail);
            // Lines revealed out of a gap are not in a hunk card: they keep
            // the gutter and divider but none of the card's outline.
            let loose = old.is_some_and(|index| matches!(rows.get(index), Some(Row::Context(_))));

            let mut outer = div()
                .flex()
                .w_full()
                .min_h(px(style.row_height()))
                .font_family(style.mono.clone())
                .text_size(px(style.font_size))
                .text_color(colors.text)
                .pl(style.px(CARD_INSET))
                .pr(style.px(CARD_INSET));
            outer = if wrap {
                outer.items_start()
            } else {
                outer.items_center().h(px(style.row_height()))
            };

            let mut card = div().flex().flex_1().min_w_0().w_full().overflow_hidden();
            if !loose {
                card = card.border_l_1().border_r_1().border_color(colors.border);
            }
            if tail {
                card = card.border_b_1().rounded_b_sm();
            }
            card = if wrap {
                card.items_start()
            } else {
                card.items_center().h_full()
            };

            outer
                .child(
                    card.child(side_cell(
                        old_line,
                        Side::Old,
                        colors,
                        style,
                        old_highlights,
                        fit.side(Side::Old),
                        tail,
                    ))
                    .child(side_cell(
                        new_line,
                        Side::New,
                        colors,
                        style,
                        new_highlights,
                        fit.side(Side::New),
                        tail,
                    )),
                )
                .into_any_element()
        }
    }
}

fn line_at(rows: &[Row], index: usize) -> Option<&DiffLine> {
    match rows.get(index) {
        Some(Row::Line(line) | Row::Context(line)) => Some(line),
        _ => None,
    }
}

/// One column of a side-by-side row: its line number, marker and text.
fn side_cell(
    line: Option<&DiffLine>,
    side: Side,
    colors: &DiffColors,
    style: &DiffStyle,
    highlights: Option<&LineHighlights>,
    fit: LineFit<'_>,
    tail: bool,
) -> Div {
    let wrap = fit.wraps();
    let number = line.and_then(|line| match side {
        Side::Old => line.old_lineno,
        Side::New => line.new_lineno,
    });
    let (background, marker) = match line.map(|line| line.kind) {
        Some(LineKind::Added) => (Some(colors.added), "+"),
        Some(LineKind::Removed) => (Some(colors.removed), "-"),
        Some(LineKind::Context) => (None, " "),
        None => (None, ""),
    };

    // An unwrapped line is as wide as its text, so a long one would paint over
    // the neighbouring column; the clip keeps each side inside its own half.
    let mut cell = div()
        .flex()
        .flex_1()
        .min_w_0()
        .w_full()
        .overflow_hidden()
        .border_l_2()
        .border_color(match side {
            // The divider between the columns, drawn on the new side only.
            Side::Old => Hsla::transparent_black(),
            Side::New => colors.border,
        });
    cell = if wrap {
        cell.items_start().min_h(px(style.row_height()))
    } else {
        cell.items_center().h_full()
    };
    if tail {
        // The tint is painted by the cell, so the card's rounded bottom
        // corners have to round the cell's own background too.
        cell = match side {
            Side::Old => cell.rounded_bl_sm(),
            Side::New => cell.rounded_br_sm(),
        };
    }
    if let Some(background) = background {
        cell = cell.bg(background);
    }

    cell.child(gutter(number, colors, style))
        .child(
            div()
                .w(style.px(MARKER_WIDTH))
                .flex_none()
                .text_color(marker_color(line.map(|line| line.kind), colors))
                .child(marker),
        )
        .when_some(line, |cell, line| {
            cell.child(line_content(line, colors, style, highlights, fit))
        })
}

/// The slim bar that stands in for the lines a gap still hides.
///
/// It sits between two hunk cards (or at a file edge), so it is drawn on the
/// pane's background rather than in a card.
pub(crate) fn gap_bar(
    gap: usize,
    hidden: u32,
    colors: &DiffColors,
    style: &DiffStyle,
    on_gap: Option<&GapHandler>,
) -> AnyElement {
    gap_bar_scoped(None, gap, hidden, colors, style, on_gap)
}

fn gap_bar_scoped(
    scope: Option<usize>,
    gap: usize,
    hidden: u32,
    colors: &DiffColors,
    style: &DiffStyle,
    on_gap: Option<&GapHandler>,
) -> AnyElement {
    let mut row = hidden_bar_shell(
        if hidden == 1 {
            t!("diff.hidden.one", count = hidden).to_string()
        } else {
            t!("diff.hidden.other", count = hidden).to_string()
        },
        colors,
        style,
    );
    if let Some(on_gap) = on_gap {
        for (id, label, action, tooltip) in [
            (
                "gap-above",
                format!("↑ {REVEAL_STEP}"),
                GapAction::Above,
                t!("diff.reveal_more_above").to_string(),
            ),
            (
                "gap-below",
                format!("↓ {REVEAL_STEP}"),
                GapAction::Below,
                t!("diff.reveal_more_below").to_string(),
            ),
            (
                "gap-all",
                "All".to_owned(),
                GapAction::All,
                t!("diff.reveal_gap").to_string(),
            ),
        ] {
            let on_gap = Rc::clone(on_gap);
            let button_id = match scope {
                Some(scope) => gpui::ElementId::named_usize(format!("{id}-{scope}"), gap),
                None => gpui::ElementId::from((id, gap)),
            };
            row = row.child(
                crate::ui::button(button_id, label)
                    .size(crate::ui::ButtonSize::Tiny)
                    .ghost()
                    .tooltip(tooltip)
                    .on_click(move |_event, window, cx| on_gap(gap, action, window, cx)),
            );
        }
    }
    row.into_any_element()
}

/// Whether a truncation bar's click reveals one step or all remaining rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapReveal {
    Step,
    All,
}

/// Renders the per-file truncation bar matching [`gap_bar`] styling, offering
/// incremental and full expansion of a capped stacked diff.
pub(crate) fn hidden_lines_bar(
    scope: usize,
    hidden: usize,
    more_label: String,
    all_label: String,
    colors: &DiffColors,
    style: &DiffStyle,
    on_reveal: impl Fn(CapReveal, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let label = if hidden == 1 {
        t!("diff.hidden.one", count = hidden).to_string()
    } else {
        t!("diff.hidden.other", count = hidden).to_string()
    };
    let on_reveal = Rc::new(on_reveal);
    let on_more = Rc::clone(&on_reveal);
    hidden_bar_shell(label, colors, style)
        .child(
            crate::ui::button(
                gpui::ElementId::named_usize("stacked-show-more", scope),
                more_label,
            )
            .size(crate::ui::ButtonSize::Tiny)
            .ghost()
            .on_click(move |_event, window, cx| on_more(CapReveal::Step, window, cx)),
        )
        .child(
            crate::ui::button(
                gpui::ElementId::named_usize("stacked-show-all", scope),
                all_label,
            )
            .size(crate::ui::ButtonSize::Tiny)
            .ghost()
            .on_click(move |_event, window, cx| on_reveal(CapReveal::All, window, cx)),
        )
        .into_any_element()
}

fn hidden_bar_shell(label: String, colors: &DiffColors, style: &DiffStyle) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .gap(style.px(8.0))
        .h(px(style.row_height()))
        .w_full()
        .bg(colors.header)
        .border_t_1()
        .border_b_1()
        .border_color(colors.border)
        .font_family(style.mono.clone())
        .text_size(px(
            (style.font_size - style.scale(1.0)).max(style.scale(9.0))
        ))
        .text_color(colors.muted)
        .child(label)
}

fn hunk_header(
    (old_start, old_len, new_start, new_len): (u32, u32, u32, u32),
    colors: &DiffColors,
    style: &DiffStyle,
) -> AnyElement {
    let text = format!("@@ -{old_start},{old_len} +{new_start},{new_len} @@");
    let card_gap = style.scale(CARD_GAP);
    let band = style.row_height() - card_gap;

    div()
        .flex()
        .flex_col()
        .h(px(style.row_height()))
        .w_full()
        .pl(style.px(CARD_INSET))
        .pr(style.px(CARD_INSET))
        .pt(px(card_gap))
        .child(
            div()
                .flex()
                .items_center()
                .flex_1()
                .w_full()
                .bg(colors.header)
                .border_t_1()
                .border_l_1()
                .border_r_1()
                .border_color(colors.border)
                .rounded_t_sm()
                .font_family(style.mono.clone())
                .text_size(px(
                    (style.font_size - style.scale(1.0)).max(style.scale(9.0))
                ))
                .line_height(px((band - style.scale(1.0)).max(style.scale(8.0))))
                .text_color(colors.muted)
                .child(div().pl_2().child(text))
                // Reserved for per-hunk actions.
                .child(div().flex_1()),
        )
        .into_any_element()
}

fn line_background(line: &DiffLine, colors: &DiffColors) -> Option<Hsla> {
    match line.kind {
        LineKind::Added => Some(colors.added),
        LineKind::Removed => Some(colors.removed),
        LineKind::Context => None,
    }
}

fn marker(kind: LineKind) -> &'static str {
    match kind {
        LineKind::Added => "+",
        LineKind::Removed => "-",
        LineKind::Context => " ",
    }
}

/// The `+`/`-` take the side's own colour rather than the gutter grey: a
/// line tint has to stay faint enough for syntax colours to read on it, so in
/// a theme whose surface already carries a hue the tint alone barely tells an
/// added line from a removed one.
fn marker_color(kind: Option<LineKind>, colors: &DiffColors) -> Hsla {
    match kind {
        Some(LineKind::Added) => colors.marker_added,
        Some(LineKind::Removed) => colors.marker_removed,
        Some(LineKind::Context) | None => colors.gutter,
    }
}

fn line_content(
    line: &DiffLine,
    colors: &DiffColors,
    style: &DiffStyle,
    highlights: Option<&LineHighlights>,
    fit: LineFit<'_>,
) -> AnyElement {
    let emphasis_bg = match line.kind {
        LineKind::Added => colors.emphasis_added,
        LineKind::Removed => colors.emphasis_removed,
        LineKind::Context => colors.emphasis_added,
    };
    let drawn = display(line, style, highlights);
    let text = styled(drawn, emphasis_bg, colors, style);

    let content = div()
        .font_family(style.mono.clone())
        .text_size(px(style.font_size))
        .text_color(colors.text);
    match fit {
        LineFit::Wrap => content
            .flex_1()
            .min_w_0()
            .whitespace_normal()
            .child(text)
            .into_any_element(),
        LineFit::Clip => content
            .flex_none()
            .whitespace_nowrap()
            .child(text)
            .into_any_element(),
        // Only the code pans; the gutters before it stay put so line numbers
        // remain readable at any offset. Every strip tracks the same handle,
        // so the whole list moves as one.
        LineFit::Pan { pan, key } => div()
            .id(("diff-pan", key))
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&pan.handle)
            .child(
                content
                    .flex_none()
                    .w(pan.width)
                    .whitespace_nowrap()
                    .child(text),
            )
            .into_any_element(),
    }
}

/// One line of code drawn with the diff's display settings: the tab width,
/// visible whitespace and syntax colours.
///
/// The diff rows use this for their line text after [`line_content`] has added
/// emphasis; a pane that shows code without changed ranges (the conflict view)
/// calls it directly so both honour the same settings.
pub fn styled_line(
    content: &str,
    style: &DiffStyle,
    highlights: Option<&LineHighlights>,
    colors: &DiffColors,
) -> StyledText {
    let drawn = DrawnLine {
        text: content.to_owned(),
        emphasis: Vec::new(),
        highlights: highlights
            .filter(|_| style.syntax)
            .map(|spans| spans.to_vec()),
    };
    let drawn = rewrite(drawn, style);
    styled(drawn, colors.emphasis_added, colors, style)
}

/// One styled text run per colour or emphasis change.
///
/// A single text element rather than a row of spans is what lets a long line
/// wrap: spans are blocks, and a wrapped block stacks instead of flowing.
fn styled(
    drawn: DrawnLine,
    emphasis_bg: Hsla,
    colors: &DiffColors,
    style: &DiffStyle,
) -> StyledText {
    let mut runs = Vec::new();
    let mut offset = 0;
    for piece in segments(&drawn.text, &drawn.emphasis, drawn.highlights.as_deref()) {
        let colour = piece.kind.map_or(colors.text, |kind| colors.syntax(kind));
        for (run, is_marker) in split_markers(piece.text, style.show_whitespace) {
            let start = offset;
            offset += run.len();
            runs.push((
                start..offset,
                HighlightStyle {
                    color: Some(if is_marker { colors.whitespace } else { colour }),
                    background_color: piece.emphasised.then_some(emphasis_bg),
                    ..HighlightStyle::default()
                },
            ));
        }
    }
    StyledText::new(drawn.text).with_highlights(runs)
}

/// One line as it is drawn: the rewritten text, its emphasis ranges and the
/// syntax spans that still apply, all in offsets into `text`.
struct DrawnLine {
    text: String,
    emphasis: Vec<Range<usize>>,
    highlights: Option<Vec<(Range<usize>, HighlightKind)>>,
}

fn display(line: &DiffLine, style: &DiffStyle, highlights: Option<&LineHighlights>) -> DrawnLine {
    let drawn = DrawnLine {
        text: line.content.clone(),
        emphasis: line.emphasis.clone(),
        highlights: highlights.cloned(),
    };
    rewrite(drawn, style)
}

/// Expands tabs and marks whitespace in `drawn`, remapping its ranges.
fn rewrite(drawn: DrawnLine, style: &DiffStyle) -> DrawnLine {
    if !style.show_whitespace && !drawn.text.contains('\t') {
        return drawn;
    }

    let (text, offsets) = display_text(&drawn.text, style.tab_width, style.show_whitespace);
    let emphasis = drawn
        .emphasis
        .iter()
        .map(|range| remap(range, &offsets))
        .collect();
    let highlights = drawn.highlights.as_ref().map(|spans| {
        spans
            .iter()
            .map(|(range, kind)| (remap(range, &offsets), *kind))
            .collect()
    });
    DrawnLine {
        text,
        emphasis,
        highlights,
    }
}

/// Rewrites a line for display: tabs expand to the next tab stop (or become
/// `→` while whitespace is visible) and spaces become `·`. The second value
/// maps every byte offset in `content` to the offset the same character has in
/// the rewritten text, which is how emphasis and syntax ranges survive.
fn display_text(content: &str, tab_width: usize, show_whitespace: bool) -> (String, Vec<usize>) {
    let tab_width = tab_width.max(1);
    let mut text = String::with_capacity(content.len());
    let mut offsets = vec![0; content.len() + 1];
    let mut column = 0;

    for (index, character) in content.char_indices() {
        for offset in &mut offsets[index..index + character.len_utf8()] {
            *offset = text.len();
        }
        match character {
            '\t' if show_whitespace => {
                text.push('\u{2192}');
                column += 1;
            }
            '\t' => {
                let width = tab_width - column % tab_width;
                text.extend(std::iter::repeat_n(' ', width));
                column += width;
            }
            ' ' if show_whitespace => {
                text.push('\u{00b7}');
                column += 1;
            }
            _ => {
                text.push(character);
                column += 1;
            }
        }
    }
    offsets[content.len()] = text.len();
    (text, offsets)
}

fn remap(range: &Range<usize>, offsets: &[usize]) -> Range<usize> {
    let map = |index: usize| offsets[index.min(offsets.len() - 1)];
    map(range.start)..map(range.end)
}

/// Splits a span into whitespace markers and ordinary text, so the markers can
/// be drawn dimmed. `markers` is false when whitespace is shown as itself.
fn split_markers(text: &str, markers: bool) -> Vec<(&str, bool)> {
    if !markers || text.is_empty() {
        return vec![(text, false)];
    }

    let mut runs = Vec::new();
    let mut start = 0;
    let mut current = None;
    for (index, character) in text.char_indices() {
        let is_marker = matches!(character, '\u{00b7}' | '\u{2192}');
        match current {
            Some(mode) if mode == is_marker => {}
            Some(mode) => {
                runs.push((&text[start..index], mode));
                start = index;
                current = Some(is_marker);
            }
            None => current = Some(is_marker),
        }
    }
    if let Some(mode) = current {
        runs.push((&text[start..], mode));
    }
    runs
}

fn gutter(number: Option<u32>, colors: &DiffColors, style: &DiffStyle) -> Div {
    let mut gutter = div()
        .flex()
        .justify_end()
        .w(style.px(GUTTER_WIDTH))
        .flex_none()
        .pr_2()
        .text_color(colors.gutter);
    if let Some(number) = number {
        gutter = gutter.child(format!("{number}"));
    }
    gutter
}

/// A run of a line with one syntax colour and/or emphasis.
#[derive(Debug, PartialEq, Eq)]
struct Piece<'a> {
    text: &'a str,
    kind: Option<HighlightKind>,
    emphasised: bool,
}

/// Splits a line into runs by syntax spans and emphasis ranges.
///
/// Both inputs are byte offsets into the same line and may overlap: a changed
/// token inside a changed line gets both a syntax colour and the emphasis
/// background. Only boundaries from either source matter, so every resulting
/// run is uniform. Ranges that fall outside the line are clamped to character
/// boundaries, which keeps a bad range from panicking the renderer.
fn segments<'a>(
    content: &'a str,
    emphasis: &[Range<usize>],
    highlights: Option<&[(Range<usize>, HighlightKind)]>,
) -> Vec<Piece<'a>> {
    let mut boundaries = vec![0, content.len()];
    for range in emphasis {
        boundaries.push(clamp_boundary(content, range.start));
        boundaries.push(clamp_boundary(content, range.end));
    }
    if let Some(highlights) = highlights {
        for (range, _) in highlights {
            boundaries.push(clamp_boundary(content, range.start));
            boundaries.push(clamp_boundary(content, range.end));
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    // Merge adjacent runs so a line without highlights is still one span
    // instead of one span per boundary.
    let mut runs: Vec<(usize, usize, Option<HighlightKind>, bool)> = Vec::new();
    for pair in boundaries.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let kind = highlights.and_then(|spans| {
            spans
                .iter()
                .find(|(range, _)| range.start <= start && end <= range.end)
                .map(|(_, kind)| *kind)
        });
        let emphasised = emphasis
            .iter()
            .any(|range| range.start <= start && end <= range.end);

        match runs.last_mut() {
            Some(last) if last.2 == kind && last.3 == emphasised => last.1 = end,
            _ => runs.push((start, end, kind, emphasised)),
        }
    }

    runs.into_iter()
        .map(|(start, end, kind, emphasised)| Piece {
            text: &content[start..end],
            kind,
            emphasised,
        })
        .collect()
}

fn clamp_boundary(content: &str, index: usize) -> usize {
    let mut index = index.min(content.len());
    while index > 0 && !content.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake;

    fn plain<'a>(pieces: &'a [Piece<'a>]) -> Vec<(&'a str, Option<HighlightKind>, bool)> {
        pieces
            .iter()
            .map(|piece| (piece.text, piece.kind, piece.emphasised))
            .collect()
    }

    fn rebuild(pieces: &[Piece<'_>]) -> String {
        pieces.iter().map(|piece| piece.text).collect()
    }

    fn line(kind: LineKind, old: Option<u32>, new: Option<u32>, content: &str) -> Row {
        Row::Line(DiffLine {
            kind,
            old_lineno: old,
            new_lineno: new,
            content: content.to_owned(),
            no_newline_at_eof: false,
            emphasis: Vec::new(),
        })
    }

    fn header() -> Row {
        Row::HunkHeader {
            old_start: 1,
            old_len: 2,
            new_start: 1,
            new_len: 2,
        }
    }

    #[test]
    fn rows_cover_every_line() {
        let diff = fake::sample_diff(1);
        let total: usize = diff.hunks.iter().map(|hunk| hunk.lines.len()).sum();
        assert_eq!(flatten(&diff).len(), total + diff.hunks.len());
    }

    #[test]
    fn split_pairs_removed_with_added() {
        let rows = vec![
            header(),
            line(LineKind::Context, Some(1), Some(1), "a"),
            line(LineKind::Removed, Some(2), None, "b"),
            line(LineKind::Removed, Some(3), None, "c"),
            line(LineKind::Added, None, Some(2), "B"),
            line(LineKind::Added, None, Some(3), "C"),
            line(LineKind::Context, Some(4), Some(4), "d"),
        ];
        assert_eq!(
            split_rows(&rows),
            vec![
                SplitRow::Header { row: 0 },
                SplitRow::Lines {
                    old: Some(1),
                    new: Some(1)
                },
                SplitRow::Lines {
                    old: Some(2),
                    new: Some(4)
                },
                SplitRow::Lines {
                    old: Some(3),
                    new: Some(5)
                },
                SplitRow::Lines {
                    old: Some(6),
                    new: Some(6)
                },
            ]
        );
    }

    #[test]
    fn split_pairs_a_longer_side_with_empty_counterparts() {
        // Three removals, one addition: the change block is three rows, the
        // last two with an empty new side.
        let rows = vec![
            header(),
            line(LineKind::Removed, Some(1), None, "a"),
            line(LineKind::Removed, Some(2), None, "b"),
            line(LineKind::Removed, Some(3), None, "c"),
            line(LineKind::Added, None, Some(1), "A"),
        ];
        assert_eq!(
            split_rows(&rows),
            vec![
                SplitRow::Header { row: 0 },
                SplitRow::Lines {
                    old: Some(1),
                    new: Some(4)
                },
                SplitRow::Lines {
                    old: Some(2),
                    new: None
                },
                SplitRow::Lines {
                    old: Some(3),
                    new: None
                },
            ]
        );
    }

    #[test]
    fn split_handles_pure_additions_and_deletions() {
        let added = vec![
            header(),
            line(LineKind::Added, None, Some(1), "a"),
            line(LineKind::Added, None, Some(2), "b"),
        ];
        assert_eq!(
            split_rows(&added),
            vec![
                SplitRow::Header { row: 0 },
                SplitRow::Lines {
                    old: None,
                    new: Some(1)
                },
                SplitRow::Lines {
                    old: None,
                    new: Some(2)
                },
            ]
        );

        let removed = vec![
            header(),
            line(LineKind::Removed, Some(1), None, "a"),
            line(LineKind::Removed, Some(2), None, "b"),
        ];
        assert_eq!(
            split_rows(&removed),
            vec![
                SplitRow::Header { row: 0 },
                SplitRow::Lines {
                    old: Some(1),
                    new: None
                },
                SplitRow::Lines {
                    old: Some(2),
                    new: None
                },
            ]
        );
    }

    #[test]
    fn split_starts_a_new_block_at_each_hunk_header() {
        let rows = vec![
            header(),
            line(LineKind::Removed, Some(1), None, "a"),
            header(),
            line(LineKind::Added, None, Some(1), "b"),
        ];
        assert_eq!(
            split_rows(&rows),
            vec![
                SplitRow::Header { row: 0 },
                SplitRow::Lines {
                    old: Some(1),
                    new: None
                },
                SplitRow::Header { row: 2 },
                SplitRow::Lines {
                    old: None,
                    new: Some(3)
                },
            ]
        );
    }

    #[test]
    fn roles_close_each_hunk_on_its_last_line() {
        let rows = vec![
            header(),
            line(LineKind::Context, Some(1), Some(1), "a"),
            line(LineKind::Removed, Some(2), None, "b"),
            line(LineKind::Added, None, Some(2), "B"),
            header(),
            line(LineKind::Added, None, Some(9), "only"),
        ];

        let roles: Vec<_> = (0..rows.len())
            .map(|index| row_role(&rows, index))
            .collect();
        assert_eq!(
            roles,
            vec![
                Some(RowRole::Header),
                Some(RowRole::Middle),
                Some(RowRole::Middle),
                Some(RowRole::Tail),
                Some(RowRole::Header),
                Some(RowRole::Tail),
            ]
        );
        assert_eq!(row_role(&rows, rows.len()), None);
    }

    #[test]
    fn split_roles_close_each_hunk_on_its_last_pair() {
        let rows = vec![
            header(),
            line(LineKind::Removed, Some(1), None, "a"),
            line(LineKind::Added, None, Some(1), "A"),
            line(LineKind::Context, Some(2), Some(2), "b"),
            header(),
            line(LineKind::Added, None, Some(9), "only"),
        ];
        let pairs = split_rows(&rows);

        let roles: Vec<_> = (0..pairs.len())
            .map(|index| split_role(&pairs, index))
            .collect();
        assert_eq!(
            roles,
            vec![
                Some(RowRole::Header),
                Some(RowRole::Middle),
                Some(RowRole::Tail),
                Some(RowRole::Header),
                Some(RowRole::Tail),
            ]
        );
        assert_eq!(split_role(&pairs, pairs.len()), None);
    }

    #[test]
    fn list_items_are_the_rows_each_layout_draws() {
        let rows = vec![
            header(),
            line(LineKind::Removed, Some(1), None, "a"),
            line(LineKind::Removed, Some(2), None, "b"),
            line(LineKind::Added, None, Some(1), "A"),
        ];

        let (unified, pairs) = list_items(&rows, false);
        assert_eq!(unified, rows.len(), "unified draws one item per row");
        assert!(pairs.is_none());

        let (split, pairs) = list_items(&rows, true);
        let pairs = pairs.expect("side-by-side pairs its rows");
        assert_eq!(split, pairs.len());
        assert_eq!(split, 3, "one hunk header and the two paired rows");
        assert!(
            split < rows.len(),
            "the blank tail rows side-by-side used to leave are gone"
        );
    }

    #[test]
    fn the_last_split_item_is_a_drawn_row() {
        // Three removals against one addition: two rows have an empty side,
        // but every item the list asks for is still painted as a row.
        let rows = vec![
            header(),
            line(LineKind::Removed, Some(1), None, "a"),
            line(LineKind::Removed, Some(2), None, "b"),
            line(LineKind::Removed, Some(3), None, "c"),
            line(LineKind::Added, None, Some(1), "A"),
            line(LineKind::Context, Some(4), Some(2), "d"),
        ];
        let (count, pairs) = list_items(&rows, true);
        let pairs = pairs.expect("side-by-side pairs its rows");
        assert_eq!(count, pairs.len());
        assert_eq!(
            pairs.last(),
            Some(&SplitRow::Lines {
                old: Some(5),
                new: Some(5)
            }),
            "the list ends on the last context row, not on an empty item"
        );
    }

    #[test]
    fn the_widest_line_is_measured_with_tabs_and_wide_characters() {
        let rows = vec![
            header(),
            line(LineKind::Context, Some(1), Some(1), "short"),
            line(LineKind::Added, None, Some(2), "\tx"),
            line(LineKind::Removed, Some(2), None, "日本語"),
        ];
        assert_eq!(max_columns(&rows, 4), 6, "three wide characters");
        assert_eq!(max_columns(&rows, 8), 9, "a tab to column 8, then one");
        assert_eq!(max_columns(&[header()], 4), 0, "headers have no code");
    }

    #[test]
    fn the_bar_shows_only_when_the_widest_line_overflows() {
        assert!(overflows(px(500.0), px(300.0)));
        assert!(!overflows(px(300.0), px(300.0)));
        assert!(!overflows(px(200.0), px(300.0)));
        assert!(
            !overflows(px(500.0), px(0.0)),
            "a strip not laid out yet has no viewport to overflow"
        );
    }

    #[test]
    fn the_pan_width_scales_with_columns_and_keeps_a_tail() {
        let style = DiffStyle {
            mono: SharedString::from("Mono"),
            font_size: 12.0,
            zoom: 2.0,
            tab_width: 4,
            split: false,
            wrap: false,
            syntax: false,
            show_whitespace: false,
        };
        assert_eq!(pan_width(0, px(7.0), &style), px(PAN_TAIL * 2.0));
        assert_eq!(pan_width(10, px(7.0), &style), px(70.0 + PAN_TAIL * 2.0));
    }

    #[test]
    fn another_diff_remeasures_and_returns_to_the_left_edge() {
        let short = vec![line(LineKind::Context, Some(1), Some(1), "ab")];
        let long = vec![line(LineKind::Context, Some(1), Some(1), "abcdefgh")];
        let mut pan = PanList::new(&short, rows_fingerprint(&short), 4);
        assert_eq!(pan.columns, 2);

        pan.handle.set_offset(point(px(-40.0), px(0.0)));
        pan.sync(&short, rows_fingerprint(&short), 4);
        assert_eq!(
            pan.handle.offset().x,
            px(-40.0),
            "same diff keeps its offset"
        );

        pan.sync(&short, rows_fingerprint(&short), 8);
        assert_eq!(
            pan.handle.offset().x,
            px(-40.0),
            "a tab change is the same text"
        );

        pan.sync(&long, rows_fingerprint(&long), 8);
        assert_eq!(pan.columns, 8);
        assert_eq!(pan.handle.offset().x, px(0.0));
    }

    #[test]
    fn side_by_side_columns_get_their_own_strip_ids() {
        let pan = Pan {
            handle: ScrollHandle::new(),
            width: px(100.0),
        };
        let fit = LineFit::Pan { pan: &pan, key: 3 };
        let key = |fit: LineFit<'_>| match fit {
            LineFit::Pan { key, .. } => key,
            _ => unreachable!("a pan stays a pan"),
        };
        assert_eq!(key(fit.side(Side::Old)), 6);
        assert_eq!(key(fit.side(Side::New)), 7);
        assert!(!fit.wraps());
        assert!(LineFit::Wrap.side(Side::New).wraps());
    }

    #[test]
    fn the_wrap_toggle_flips_the_preference() {
        let mut settings = Settings::default();
        let before = settings.diff.wrap_lines;
        toggle_wrap_lines(&mut settings);
        assert_eq!(settings.diff.wrap_lines, !before);
        toggle_wrap_lines(&mut settings);
        assert_eq!(settings.diff.wrap_lines, before);
    }

    #[test]
    fn the_wrapped_list_sees_row_changes() {
        let rows = Rc::new(vec![line(LineKind::Context, Some(1), Some(1), "alpha")]);
        assert_eq!(rows_fingerprint(&rows), rows_fingerprint(&rows));

        let other = Rc::new(vec![line(LineKind::Context, Some(1), Some(1), "beta")]);
        assert_ne!(
            rows_fingerprint(&rows),
            rows_fingerprint(&other),
            "same length, different text"
        );

        let longer = Rc::new(vec![
            line(LineKind::Context, Some(1), Some(1), "alpha"),
            line(LineKind::Context, Some(2), Some(2), "next"),
        ]);
        assert_ne!(rows_fingerprint(&rows), rows_fingerprint(&longer));
    }

    #[test]
    fn the_wrapped_list_sees_font_and_tab_changes() {
        let style = DiffStyle {
            mono: SharedString::default(),
            font_size: 12.5,
            zoom: 1.0,
            tab_width: 4,
            split: false,
            wrap: true,
            syntax: true,
            show_whitespace: false,
        };
        let key = style.fingerprint();
        assert_eq!(key, style.clone().fingerprint());

        assert_ne!(
            key,
            DiffStyle {
                font_size: 18.0,
                ..style.clone()
            }
            .fingerprint(),
            "a larger font wraps sooner"
        );
        assert_ne!(
            key,
            DiffStyle {
                tab_width: 9,
                ..style.clone()
            }
            .fingerprint(),
            "a wider tab pushes text further"
        );
        assert_ne!(
            key,
            DiffStyle {
                show_whitespace: true,
                ..style.clone()
            }
            .fingerprint(),
            "markers take the width a tab used to"
        );
    }

    #[test]
    fn tabs_expand_to_the_next_tab_stop() {
        let (text, offsets) = display_text("a\tb", 4, false);
        assert_eq!(text, "a   b");
        assert_eq!(offsets[2], 4, "the character after the tab moved to 4");
        assert_eq!(
            offsets[1], 1,
            "the tab itself starts after the first column"
        );

        let (text, _) = display_text("\tx", 8, false);
        assert_eq!(text, "        x");
    }

    #[test]
    fn visible_whitespace_replaces_spaces_and_tabs() {
        let (text, offsets) = display_text("a b\tc", 2, true);
        assert_eq!(text, "a\u{00b7}b\u{2192}c");
        assert_eq!(offsets[3], 4, "offsets follow the wider markers");
    }

    #[test]
    fn emphasis_survives_tab_expansion() {
        let mut line = DiffLine {
            kind: LineKind::Added,
            old_lineno: None,
            new_lineno: Some(1),
            content: "a\tb".to_owned(),
            no_newline_at_eof: false,
            emphasis: vec![Range { start: 2, end: 3 }],
        };
        let style = DiffStyle {
            mono: SharedString::default(),
            font_size: 12.5,
            zoom: 1.0,
            tab_width: 4,
            split: false,
            wrap: false,
            syntax: true,
            show_whitespace: false,
        };
        let drawn = display(&line, &style, None);
        assert_eq!(drawn.text, "a   b");
        assert_eq!(drawn.emphasis, vec![Range { start: 4, end: 5 }]);

        // The emphasis covers exactly the `b`, which is the last run.
        let pieces = segments(&drawn.text, &drawn.emphasis, None);
        assert_eq!(
            plain(&pieces),
            vec![("a   ", None, false), ("b", None, true)]
        );

        line.emphasis.clear();
    }

    #[test]
    fn whitespace_markers_are_split_into_their_own_runs() {
        assert_eq!(
            split_markers("a\u{00b7}b", true),
            vec![("a", false), ("\u{00b7}", true), ("b", false)]
        );
        assert_eq!(split_markers("plain", false), vec![("plain", false)]);
        assert_eq!(
            split_markers("\u{2192}\u{2192}", true),
            vec![("\u{2192}\u{2192}", true)]
        );
    }

    #[test]
    fn emphasis_is_split_out_of_plain_text() {
        let pieces = segments("abcdef", &[Range { start: 2, end: 4 }], None);
        assert_eq!(
            plain(&pieces),
            vec![("ab", None, false), ("cd", None, true), ("ef", None, false)]
        );
    }

    #[test]
    fn overlapping_ranges_are_merged() {
        let pieces = segments(
            "abcdef",
            &[Range { start: 1, end: 3 }, Range { start: 2, end: 5 }],
            None,
        );
        assert_eq!(
            plain(&pieces),
            vec![("a", None, false), ("bcde", None, true), ("f", None, false)]
        );
    }

    #[test]
    fn highlights_colour_tokens_without_losing_text() {
        let highlights = vec![
            (Range { start: 0, end: 3 }, HighlightKind::Keyword),
            (Range { start: 4, end: 5 }, HighlightKind::Variable),
        ];
        let pieces = segments("let x = 1;", &[], Some(highlights.as_slice()));

        assert_eq!(rebuild(&pieces), "let x = 1;");
        assert_eq!(
            plain(&pieces),
            vec![
                ("let", Some(HighlightKind::Keyword), false),
                (" ", None, false),
                ("x", Some(HighlightKind::Variable), false),
                (" = 1;", None, false),
            ]
        );
    }

    #[test]
    fn syntax_and_emphasis_overlap_on_one_token() {
        let highlights = vec![(Range { start: 0, end: 3 }, HighlightKind::Keyword)];
        let pieces = segments(
            "let value",
            &[Range { start: 0, end: 3 }],
            Some(highlights.as_slice()),
        );

        assert_eq!(rebuild(&pieces), "let value");
        assert_eq!(
            plain(&pieces),
            vec![
                ("let", Some(HighlightKind::Keyword), true),
                (" value", None, false),
            ]
        );
    }

    #[test]
    fn out_of_range_spans_are_clamped_to_char_boundaries() {
        let highlights = vec![
            (Range { start: 0, end: 900 }, HighlightKind::String),
            (Range { start: 90, end: 95 }, HighlightKind::Number),
        ];
        let pieces = segments(
            "héllo",
            &[Range { start: 3, end: 999 }],
            Some(highlights.as_slice()),
        );

        assert_eq!(rebuild(&pieces), "héllo");
        for piece in &pieces {
            assert!(!piece.text.is_empty());
        }
        assert!(pieces.iter().any(|piece| piece.emphasised));
    }

    #[test]
    fn no_highlights_keeps_one_span_per_emphasis_run() {
        let pieces = segments("unchanged", &[], None);
        assert_eq!(plain(&pieces), vec![("unchanged", None, false)]);
    }

    #[test]
    fn rows_grow_with_a_larger_code_font() {
        let style = DiffStyle {
            mono: SharedString::default(),
            font_size: 22.0,
            zoom: 1.0,
            tab_width: 4,
            split: false,
            wrap: false,
            syntax: true,
            show_whitespace: false,
        };
        assert!(style.row_height() > ROW_HEIGHT);
        assert_eq!(
            style.clone().one_line_per_row().row_height(),
            style.row_height()
        );
    }

    #[test]
    fn diff_style_scales_metrics_proportionally_with_zoom() {
        let base = DiffStyle {
            mono: SharedString::default(),
            font_size: 12.0,
            zoom: 1.0,
            tab_width: 4,
            split: false,
            wrap: false,
            syntax: true,
            show_whitespace: false,
        };
        let zoomed = DiffStyle {
            mono: SharedString::default(),
            font_size: 18.0,
            zoom: 1.5,
            tab_width: 4,
            split: false,
            wrap: false,
            syntax: true,
            show_whitespace: false,
        };
        assert_eq!(base.row_height(), ROW_HEIGHT);
        assert_eq!(zoomed.row_height(), ROW_HEIGHT * 1.5);
        assert_eq!(zoomed.scale(GUTTER_WIDTH), GUTTER_WIDTH * 1.5);
    }

    #[test]
    fn diff_colours_come_from_the_design_palette() {
        let design = crate::style::Design::default();
        let colors = DiffColors::from_design(&design);

        assert_eq!(colors.text, design.text);
        assert_eq!(colors.muted, design.muted);
        assert_eq!(colors.border, design.border);
        assert_eq!(colors.added, design.diff_added_bg);
        assert_eq!(colors.removed, design.diff_removed_bg);
        assert_eq!(colors.emphasis_added, design.diff_added_word);
        assert_eq!(colors.emphasis_removed, design.diff_removed_word);
        assert_eq!(colors.header, design.diff_hunk_header);
        assert_eq!(colors.gutter, design.diff_gutter_fg);
        assert_eq!(colors.whitespace, design.diff_whitespace);
        assert_eq!(colors.selection, design.accent);
        assert_eq!(colors.overview_added, design.add_text);
        assert_eq!(colors.overview_removed, design.remove_text);
        assert_eq!(colors.overview_modified, design.accent);

        for kind in [
            HighlightKind::Keyword,
            HighlightKind::String,
            HighlightKind::Comment,
            HighlightKind::Function,
            HighlightKind::Type,
            HighlightKind::Constant,
            HighlightKind::Number,
            HighlightKind::Variable,
            HighlightKind::Property,
            HighlightKind::Operator,
            HighlightKind::Punctuation,
            HighlightKind::Attribute,
            HighlightKind::Tag,
            HighlightKind::Label,
            HighlightKind::Escape,
            HighlightKind::Embedded,
        ] {
            assert_eq!(
                colors.syntax(kind),
                design.syntax(kind),
                "{kind:?} must keep the design's colour"
            );
        }
    }

    #[test]
    fn diff_colours_follow_the_theme() {
        let light = DiffColors::from_theme(&Theme::default());
        let mut dark_theme = Theme::default();
        dark_theme.mode = gpui_component::ThemeMode::Dark;
        let dark = DiffColors::from_theme(&dark_theme);

        assert_ne!(light.added, dark.added);
        assert_ne!(light.removed, dark.removed);
        assert_ne!(light.header, dark.header);
        assert_ne!(light.overview_added, dark.overview_added);
        assert_ne!(light.overview_removed, dark.overview_removed);
        assert_ne!(
            light.syntax(HighlightKind::String),
            dark.syntax(HighlightKind::String)
        );
    }

    // -----------------------------------------------------------------------
    // The overview ruler's marks.
    // -----------------------------------------------------------------------

    fn context_row() -> Row {
        line(LineKind::Context, Some(1), Some(1), "context")
    }

    fn added_row() -> Row {
        line(LineKind::Added, None, Some(1), "added")
    }

    fn removed_row() -> Row {
        line(LineKind::Removed, Some(1), None, "removed")
    }

    #[test]
    fn an_empty_diff_has_no_overview_marks() {
        assert!(overview_marks(&[], false, 120.0).is_empty());
        assert!(overview_marks(&[], true, 120.0).is_empty());
        assert!(overview_marks(&[], false, 0.0).is_empty());

        let rows = vec![header(), context_row()];
        assert!(
            overview_marks(&rows, false, 120.0).is_empty(),
            "headers and context are not changes"
        );
    }

    #[test]
    fn a_single_change_is_a_mark_at_its_list_item() {
        let rows = vec![header(), context_row(), added_row(), context_row()];
        let marks = overview_marks(&rows, false, 80.0);

        assert_eq!(marks.len(), 1, "one change, one mark");
        assert_eq!(marks[0].kind, MarkKind::Added);
        assert_eq!(
            marks[0].row, 2,
            "the mark points at the row the change starts on"
        );
        assert_eq!(marks[0].top, 40.0, "two rows in of four");
        assert_eq!(marks[0].height, 20.0, "one row of four");
    }

    #[test]
    fn adjacent_changes_merge_into_one_mark() {
        let rows = vec![header(), added_row(), added_row(), context_row()];
        let marks = overview_marks(&rows, false, 80.0);

        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].kind, MarkKind::Added);
        assert_eq!(marks[0].row, 1);
        assert_eq!(marks[0].height, 40.0, "two of four rows");
    }

    #[test]
    fn a_removal_followed_by_an_addition_reads_as_modified() {
        let rows = vec![header(), removed_row(), added_row(), context_row()];
        let marks = overview_marks(&rows, false, 80.0);

        assert_eq!(marks.len(), 1, "one replaced line, one mark");
        assert_eq!(marks[0].kind, MarkKind::Modified);
        assert_eq!(marks[0].row, 1);
    }

    #[test]
    fn a_one_line_change_stays_at_least_two_pixels_tall() {
        // 1000 rows in an 80 pixel strip: one row is 0.08px, far below the
        // minimum, so the mark is padded to MIN_MARK_HEIGHT.
        let mut rows = vec![header()];
        rows.extend((0..998).map(|_| context_row()));
        rows.insert(500, added_row());

        let marks = overview_marks(&rows, false, 80.0);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].height, MIN_MARK_HEIGHT);
        assert!(marks[0].top <= 40.0 && marks[0].top + marks[0].height >= 40.0);
    }

    #[test]
    fn marks_that_would_overlap_after_padding_are_merged() {
        let mut rows = vec![header()];
        rows.extend((0..20).map(|_| context_row()));
        rows[10] = added_row();
        rows[12] = removed_row();

        let marks = overview_marks(&rows, false, 20.0);
        assert_eq!(
            marks.len(),
            1,
            "two changes with a single context row between them overlap once padded"
        );
        assert_eq!(marks[0].kind, MarkKind::Modified, "added and removed");
        assert_eq!(marks[0].row, 10);
        assert!(marks[0].top + marks[0].height <= 20.0);
    }

    #[test]
    fn a_collapsed_region_takes_up_its_placeholder_row() {
        let rows = vec![
            Row::Gap { gap: 0, hidden: 40 },
            header(),
            context_row(),
            added_row(),
        ];
        let marks = overview_marks(&rows, false, 80.0);

        assert_eq!(marks.len(), 1);
        assert_eq!(
            marks[0].top, 60.0,
            "the gap bar, header and context still occupy rows"
        );
        assert_eq!(marks[0].height, 20.0);
    }

    #[test]
    fn a_mark_at_the_bottom_stays_inside_the_ruler() {
        let mut rows = vec![header()];
        rows.extend((0..10).map(|_| context_row()));
        rows.push(added_row());

        let marks = overview_marks(&rows, false, 20.0);
        assert_eq!(marks.len(), 1);
        assert!(marks[0].top >= 0.0);
        assert!(marks[0].top + marks[0].height <= 20.0 + f32::EPSILON);
    }

    #[test]
    fn side_by_side_pairs_a_replacement_as_modified() {
        let rows = vec![header(), removed_row(), added_row(), context_row()];
        let marks = overview_marks(&rows, true, 90.0);

        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].kind, MarkKind::Modified);
        assert_eq!(
            marks[0].row, 1,
            "side-by-side draws the pair as one list item"
        );
        assert_eq!(marks[0].top, 30.0, "item one of three");
        assert_eq!(marks[0].height, 30.0);
    }

    #[test]
    fn side_by_side_keeps_pure_additions_and_removals_apart() {
        let rows = vec![
            header(),
            removed_row(),
            added_row(),
            added_row(),
            context_row(),
        ];
        let pairs = overview_items(&rows, true);
        // Pairs: header, (removed, added), (empty, added), context.
        assert_eq!(
            pairs,
            vec![None, Some(MarkKind::Modified), Some(MarkKind::Added), None]
        );
    }

    // -----------------------------------------------------------------------
    // Context expansion and the whole-file view.
    // -----------------------------------------------------------------------

    use lamina_core::diff::{DiffOptions, gaps, line_count, within_expand_cap};
    use lamina_core::session::DiffRequest;

    fn diff_between(old: &str, new: &str, context_lines: u32) -> FileDiff {
        lamina_core::diff::diff_text(
            old.as_bytes(),
            new.as_bytes(),
            &DiffOptions {
                context_lines,
                ..DiffOptions::default()
            },
        )
    }

    fn numbered(lines: usize) -> String {
        (1..=lines).map(|line| format!("line {line}\n")).collect()
    }

    fn view_of(old: &str, new: &str) -> DiffView {
        let diff = diff_between(old, new, 3);
        let gaps = gaps(&diff, line_count(old), line_count(new));
        DiffView {
            request: DiffRequest::Staged {
                path: "a.txt".into(),
            },
            diff,
            old_highlights: Arc::new(Vec::new()),
            new_highlights: Arc::new(Vec::new()),
            old_text: Arc::from(old),
            new_text: Arc::from(new),
            old_encoding: lamina_core::encoding::TextEncoding::UTF_8,
            new_encoding: lamina_core::encoding::TextEncoding::UTF_8,
            gaps: Arc::from(gaps),
            lfs: None,
            image: None,
        }
    }

    fn drawn_lines(rows: &[Row]) -> Vec<&DiffLine> {
        rows.iter()
            .filter_map(|row| match row {
                Row::Line(line) | Row::Context(line) => Some(line),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_gap_bar_sits_between_the_revealed_lines() {
        let old = numbered(60);
        let new = old
            .replace("line 1\n", "FIRST\n")
            .replace("line 60\n", "LAST\n");
        let view = view_of(&old, &new);
        let mut context = DiffContext::default();
        assert!(context.expand(1, GapAction::Above, &view));

        let rows = context.rows(&view);
        let bars: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| matches!(row, Row::Gap { .. }).then_some(index))
            .collect();
        assert_eq!(bars.len(), 1, "one bar for the one gap with much to show");

        let bar = bars[0];
        assert!(
            matches!(rows.get(bar), Some(Row::Gap { gap: 1, hidden: 32 })),
            "52 lines sit between the two hunks, 20 of them now above the bar"
        );
        let above = drawn_lines(&rows[..bar]);
        let revealed = &above[above.len() - REVEAL_STEP as usize..];
        assert_eq!(revealed.first().and_then(|line| line.new_lineno), Some(5));
        assert_eq!(revealed.last().and_then(|line| line.old_lineno), Some(24));
        assert!(revealed.iter().all(|line| line.kind == LineKind::Context));
        assert_eq!(
            drawn_lines(&rows[bar + 1..])
                .first()
                .and_then(|line| line.new_lineno),
            Some(57),
            "nothing is revealed below the bar yet, so the next hunk follows it"
        );
    }

    #[test]
    fn whole_file_is_the_same_as_a_huge_context_diff() {
        let old = numbered(40);
        let new = old
            .replace("line 9\n", "NINE\n")
            .replace("line 30\n", "THIRTY\n");
        let view = view_of(&old, &new);

        let mut context = DiffContext::default();
        assert!(context.toggle_whole_file(&view));
        assert!(context.is_whole_file());
        let rows = context.rows(&view);
        let expanded = drawn_lines(&rows);

        // The same file compared with more context than it has lines: one hunk
        // carrying every line, in the same order.
        let huge = diff_between(&old, &new, u32::MAX);
        let expected: Vec<&DiffLine> = huge.hunks.iter().flat_map(|hunk| &hunk.lines).collect();
        assert_eq!(expanded, expected);

        // The unified rows are a header followed by that stream; the list can
        // switch to side-by-side without losing a line.
        let (count, pairs) = list_items(&rows, true);
        assert!(count > 0);
        assert_eq!(pairs.expect("side-by-side pairs").len(), count);
    }

    #[test]
    fn expanding_below_reveals_the_end_of_the_gap() {
        let old = numbered(60);
        let new = old
            .replace("line 1\n", "FIRST\n")
            .replace("line 60\n", "LAST\n");
        let view = view_of(&old, &new);
        let mut context = DiffContext::default();
        context.expand(1, GapAction::Below, &view);

        let rows = context.rows(&view);
        let bar = rows
            .iter()
            .position(|row| matches!(row, Row::Gap { .. }))
            .expect("most of the gap is still hidden");
        let below: Vec<Option<u32>> = drawn_lines(&rows[bar + 1..])
            .into_iter()
            .map(|line| line.new_lineno)
            .collect();
        assert_eq!(below.first().copied().flatten(), Some(37));
        assert_eq!(
            below.get(REVEAL_STEP as usize - 1).copied().flatten(),
            Some(56),
            "twenty lines are revealed just before the next hunk"
        );

        // Revealing all of it drops the bar and keeps both ends.
        assert!(context.expand(1, GapAction::All, &view));
        let rows = context.rows(&view);
        assert!(!rows.iter().any(|row| matches!(row, Row::Gap { .. })));
        let numbers: Vec<Option<u32>> = drawn_lines(&rows)
            .into_iter()
            .filter(|line| line.kind == LineKind::Context)
            .map(|line| line.new_lineno)
            .collect();
        assert!(numbers.contains(&Some(5)));
        assert!(numbers.contains(&Some(56)));
    }

    #[test]
    fn toggle_whole_file_leaves_a_too_large_file_alone() {
        let big = "x".repeat(lamina_core::diff::MAX_EXPAND_BYTES + 1);
        let view = DiffView {
            request: DiffRequest::Staged {
                path: "a.txt".into(),
            },
            diff: FileDiff::default(),
            old_highlights: Arc::new(Vec::new()),
            new_highlights: Arc::new(Vec::new()),
            lfs: None,
            old_text: Arc::from(big.clone()),
            new_text: Arc::from("a\n"),
            old_encoding: lamina_core::encoding::TextEncoding::UTF_8,
            new_encoding: lamina_core::encoding::TextEncoding::UTF_8,
            gaps: Arc::from(vec![lamina_core::diff::Gap {
                old_start: 1,
                new_start: 1,
                len: 1,
            }]),
            image: None,
        };
        assert!(!within_expand_cap(&view.old_text, &view.new_text));

        let mut context = DiffContext::default();
        assert!(
            !context.toggle_whole_file(&view),
            "the rows must not be rebuilt for a file past the cap"
        );
        assert!(!context.is_whole_file());
        assert!(context.notice().is_some());

        assert!(!context.expand(0, GapAction::All, &view));
        assert!(context.notice().is_some());

        // Twenty lines at a time stays cheap whatever the file size.
        assert!(context.expand(0, GapAction::Above, &view));
        assert!(context.notice().is_none());
    }
}
