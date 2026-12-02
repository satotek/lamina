//! Path text in list rows.
//!
//! Every file list ends a row with the same muted directory behind the name.
//! A narrow row has to cut that directory, and cutting its end hides exactly
//! the components that tell two files apart: `Platforms/Android` and
//! `Platforms/iOS` both read `Platforms/…`. The directory is therefore cut
//! from its start, so the tail — the part that differs between rows — stays
//! on screen.

use gpui::{Div, ParentElement as _, SharedString, Styled as _, div};
use gpui_component::tooltip::Tooltip;

use super::row::RowTipExt;
use crate::style::Design;

/// Columns a row's directory may take before [`ellipsize_start`] cuts it.
///
/// Rows cap the directory at about 110 px. At the 11 px row text that is
/// roughly twenty narrow characters, which still holds a two-component tail
/// such as `…/Platforms/Android`.
const MAX_DIRECTORY_COLUMNS: usize = 20;

/// The muted directory that trails a file name in a list row.
///
/// The label is shortened with [`ellipsize_start`], and GPUI's own start-side
/// ellipsis takes over when the row turns out narrower than that column
/// budget, so the tail survives either cut.
pub fn file_directory(dir: impl Into<SharedString>, max_width: f32, design: &Design) -> Div {
    let dir = dir.into();
    let label = ellipsize_start(&dir, |candidate| {
        lamina_core::text::display_width(candidate) <= MAX_DIRECTORY_COLUMNS
    });
    div()
        .max_w(design.px(max_width))
        .flex_none()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis_start()
        .text_size(design.px(11.0))
        .text_color(design.muted)
        .child(label)
}

/// Shows `path` in full while the row is hovered, so a cut row is still read.
pub fn path_tooltip<E: RowTipExt>(element: E, path: impl Into<SharedString>) -> E {
    let path = path.into();
    element.row_tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
}

/// `path` cut down from the start until `fits` accepts it.
///
/// Whole leading components are dropped first, so the cut lands on a `/`
/// boundary and the remaining components stay readable (`…/Platforms/Android`).
/// When even the last component does not fit it is cut on a character boundary
/// instead, never inside a character or before a combining mark.
pub fn ellipsize_start(path: &str, fits: impl Fn(&str) -> bool) -> String {
    if path.is_empty() || fits(path) {
        return path.to_owned();
    }
    let mut components: Vec<&str> = path
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    let Some(last) = components.pop() else {
        return if fits("…") {
            "…".to_owned()
        } else {
            String::new()
        };
    };
    // Drop one leading component at a time, longest tail first. The last
    // candidate is the path's own component, which names the file's directory.
    for start in 1..=components.len() {
        let mut candidate = String::from("…");
        for component in &components[start..] {
            candidate.push('/');
            candidate.push_str(component);
        }
        candidate.push('/');
        candidate.push_str(last);
        if fits(&candidate) {
            return candidate;
        }
    }
    // Even the last component alone is too wide: keep its widest suffix that
    // still fits.
    for (index, character) in last.char_indices().skip(1) {
        // A leading combining mark would lose the base it draws on.
        let glyph = &last[index..index + character.len_utf8()];
        if lamina_core::text::display_width(glyph) == 0 {
            continue;
        }
        let candidate = format!("…/{}", &last[index..]);
        if fits(&candidate) {
            return candidate;
        }
    }
    if fits("…") {
        "…".to_owned()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(max: usize) -> impl Fn(&str) -> bool {
        move |text| lamina_core::text::display_width(text) <= max
    }

    #[test]
    fn a_path_that_fits_is_kept() {
        assert_eq!(ellipsize_start("src/ui", budget(20)), "src/ui");
        assert_eq!(
            ellipsize_start("src/ui", budget(6)),
            "src/ui",
            "a path exactly at the budget is not cut"
        );
        assert_eq!(ellipsize_start("", budget(20)), "");
        assert_eq!(ellipsize_start("", budget(0)), "");
    }

    #[test]
    fn whole_trailing_components_are_kept() {
        assert_eq!(
            ellipsize_start("Frameworks/Platforms/Android", budget(19)),
            "…/Platforms/Android",
            "the cut lands on a '/' boundary"
        );
        assert_eq!(
            ellipsize_start("Frameworks/Platforms/Android", budget(9)),
            "…/Android",
            "components are dropped until the tail fits"
        );
        assert_eq!(
            ellipsize_start("/srv/repo/crates/app/src", budget(10)),
            "…/app/src"
        );
    }

    #[test]
    fn a_component_that_does_not_fit_is_cut_on_a_character() {
        assert_eq!(
            ellipsize_start("a/very-long-component", budget(10)),
            "…/omponent",
        );
        assert_eq!(
            ellipsize_start("Platforms", budget(5)),
            "…/rms",
            "a lone component is shortened from its start"
        );
    }

    #[test]
    fn unicode_is_cut_between_characters() {
        assert_eq!(ellipsize_start("日本語/ファイル", budget(6)), "…/イル");
        assert_eq!(
            ellipsize_start("😀😀😀", budget(4)),
            "…/😀",
            "a two-column character is kept whole or dropped whole"
        );
    }

    #[test]
    fn a_combining_mark_stays_with_its_base() {
        let path = "xye\u{0301}clair";
        assert_eq!(lamina_core::text::display_width(path), 8);
        assert_eq!(
            ellipsize_start(path, budget(7)),
            "…/clair",
            "the suffix must not begin with a detached accent"
        );
    }

    #[test]
    fn an_empty_budget_leaves_only_the_marker_when_it_fits() {
        assert_eq!(ellipsize_start("src/ui", budget(0)), "");
        assert_eq!(ellipsize_start("src/ui", budget(1)), "…");
    }
}
