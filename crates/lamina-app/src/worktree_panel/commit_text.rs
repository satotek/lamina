//! The commit message guide: the subject counter, the body length hint and the
//! paragraph hint.
//!
//! The rules work on plain strings so they are tested without a window, and
//! they never refuse a commit: a long subject or body only changes a colour or
//! adds a line of text.
//!
//! Lengths count Unicode scalar values (`char`s), which is what CJK text
//! counts per character and what a person can point at. An emoji assembled from
//! several scalars, or a letter with combining marks, counts each scalar;
//! counting grapheme clusters would need a segmentation table for a hint that
//! has no say in whether the commit runs.

/// The subject length the counter aims at. Above this the counter warns; it
/// never blocks the commit.
pub(crate) const SUBJECT_HINT: usize = 50;

/// The body-line guideline. Body lines longer than this are counted in a hint.
pub(crate) const BODY_LIMIT: usize = 72;

/// How the subject counter reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubjectTone {
    Normal,
    Warning,
    Danger,
}

/// What the commit box shows for one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MessageGuide {
    /// Unicode scalar values in the first line.
    pub subject_chars: usize,
    pub subject_tone: SubjectTone,
    /// Lines from the third onwards longer than [`BODY_LIMIT`].
    pub long_body_lines: usize,
    /// The second line has text, so the message has no blank line between the
    /// subject and the body.
    pub crowded_second_line: bool,
}

/// Analyse `message`, with `hard_limit` as the length the counter turns red at.
///
/// `hard_limit` is the existing `behaviour.summary_length_hint` setting; the
/// warning step is always [`SUBJECT_HINT`]. A hard limit at or below the
/// warning step collapses the warning range instead of extending it.
pub(crate) fn guide(message: &str, hard_limit: usize) -> MessageGuide {
    let subject_chars = subject_length(message);
    MessageGuide {
        subject_chars,
        subject_tone: subject_tone(subject_chars, hard_limit),
        long_body_lines: long_body_lines(message),
        crowded_second_line: second_line_filled(message),
    }
}

/// The first line in Unicode scalar values.
pub(crate) fn subject_length(message: &str) -> usize {
    message.lines().next().unwrap_or_default().chars().count()
}

fn subject_tone(length: usize, hard_limit: usize) -> SubjectTone {
    if length > hard_limit {
        SubjectTone::Danger
    } else if length > SUBJECT_HINT {
        SubjectTone::Warning
    } else {
        SubjectTone::Normal
    }
}

/// Body lines are the third line onwards: the first two are the subject and
/// the blank line the convention puts after it.
fn long_body_lines(message: &str) -> usize {
    message
        .lines()
        .skip(2)
        .filter(|line| line.chars().count() > BODY_LIMIT)
        .count()
}

fn second_line_filled(message: &str) -> bool {
    message
        .lines()
        .nth(1)
        .is_some_and(|line| !line.trim().is_empty())
}

/// The template's comment lines, exactly as they start a line.
///
/// Trailing whitespace is dropped so the comparison at commit time does not
/// depend on an editor that strips it.
pub(crate) fn comment_lines(text: &str, comment: &str) -> Vec<String> {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !comment.is_empty() && line.starts_with(comment))
        .map(str::to_owned)
        .collect()
}

/// Remove the template's own comment lines from `message`.
///
/// Only the lines the template contributed are dropped: the app commits with
/// `git commit -F -`, whose `whitespace` cleanup keeps `#` lines, and a `#`
/// line the person typed is not something the template asked to remove.
///
/// When a line is dropped, the rest gets git's `strip` cleanup, which is what
/// an editor-based `git commit` applies to the template: trailing whitespace
/// goes, runs of blank lines collapse to one, and the ends lose their blank
/// lines. Without a removed line the message is returned byte for byte, so a
/// message that never touched the template keeps the person's own layout.
pub(crate) fn strip_template_comments(message: &str, comments: &[String]) -> String {
    if comments.is_empty() {
        return message.to_owned();
    }
    let mut kept = Vec::new();
    let mut removed = false;
    for line in message.lines() {
        let line = line.trim_end();
        if comments.iter().any(|comment| comment == line) {
            removed = true;
            continue;
        }
        kept.push(line);
    }
    if !removed {
        return message.to_owned();
    }
    let mut cleaned = String::with_capacity(message.len());
    let mut wrote = false;
    let mut blank = false;
    for line in kept {
        if line.is_empty() {
            blank = wrote;
            continue;
        }
        if blank {
            cleaned.push('\n');
            blank = false;
        }
        cleaned.push_str(line);
        cleaned.push('\n');
        wrote = true;
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counter_steps_from_normal_to_warning_to_danger() {
        assert_eq!(guide("", 72).subject_tone, SubjectTone::Normal);
        assert_eq!(guide(&"s".repeat(50), 72).subject_tone, SubjectTone::Normal);
        assert_eq!(
            guide(&"s".repeat(51), 72).subject_tone,
            SubjectTone::Warning
        );
        assert_eq!(
            guide(&"s".repeat(72), 72).subject_tone,
            SubjectTone::Warning
        );
        assert_eq!(guide(&"s".repeat(73), 72).subject_tone, SubjectTone::Danger);
    }

    #[test]
    fn the_hard_limit_comes_from_the_setting() {
        assert_eq!(
            guide(&"s".repeat(100), 120).subject_tone,
            SubjectTone::Warning
        );
        assert_eq!(
            guide(&"s".repeat(121), 120).subject_tone,
            SubjectTone::Danger
        );
        assert_eq!(
            guide(&"s".repeat(40), 30).subject_tone,
            SubjectTone::Danger,
            "a limit below the warning step leaves no warning range"
        );
    }

    #[test]
    fn the_subject_counts_scalars_not_bytes() {
        assert_eq!(subject_length(&"変更".repeat(25)), 50);
        assert_eq!(
            guide(&format!("{}\n\nbody", "é".repeat(72)), 72).subject_chars,
            72
        );
        assert_eq!(
            subject_length("subject\n\nbody that is long but irrelevant"),
            "subject".len()
        );
    }

    #[test]
    fn body_lines_are_counted_from_the_third_line() {
        let message = format!(
            "{}\n\n{}\nshort\n{}",
            "s".repeat(80),
            "b".repeat(73),
            "c".repeat(72)
        );
        let guide = guide(&message, 72);
        assert_eq!(
            guide.long_body_lines, 1,
            "the subject and line two do not count"
        );
        assert!(!guide.crowded_second_line);
    }

    #[test]
    fn a_filled_second_line_is_reported() {
        assert!(!guide("subject", 72).crowded_second_line);
        assert!(!guide("subject\n", 72).crowded_second_line);
        assert!(!guide("subject\n\nbody", 72).crowded_second_line);
        assert!(guide("subject\nbody", 72).crowded_second_line);
        assert!(
            !guide("subject\n   \nbody", 72).crowded_second_line,
            "a whitespace-only line still separates the paragraphs"
        );
    }

    #[test]
    fn template_comment_lines_are_collected_without_trailing_space() {
        let text = "# first\nsubject\n\n# second  \nbody # not a comment\n";
        assert_eq!(comment_lines(text, "#"), ["# first", "# second"]);
        assert_eq!(comment_lines(text, ";"), Vec::<String>::new());
        assert_eq!(comment_lines(text, ""), Vec::<String>::new());
    }

    #[test]
    fn only_the_templates_own_comment_lines_are_stripped() {
        let template = "subject\n\n# Write your message here\nbody\n";
        let comments = comment_lines(template, "#");
        assert_eq!(
            strip_template_comments(template, &comments),
            "subject\n\nbody\n"
        );
        let edited = "subject\n\n# Write your message here\nbody\n# my own note\n";
        assert_eq!(
            strip_template_comments(edited, &comments),
            "subject\n\nbody\n# my own note\n",
            "a comment the person typed is part of the message"
        );
        assert_eq!(
            strip_template_comments(template, &[]),
            template,
            "without a template nothing changes"
        );
        assert_eq!(
            strip_template_comments("# gone\r\nsubject   \r\n", &["# gone".to_owned()]),
            "subject\n",
            "git's cleanup also trims trailing whitespace and normalises line ends"
        );
    }
}
