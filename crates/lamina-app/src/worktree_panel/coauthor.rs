//! `Co-authored-by` completion in the commit box.
//!
//! The trailer is the one structure git itself understands in a message, so the
//! completion is driven by the text: typing the trailer at the start of a line
//! looks up the repository's recent authors and filters them by what follows
//! the colon.
//!
//! Everything that decides *what* to offer is a plain function over text and a
//! list of authors; the commit box owns only the popup state and the key
//! handling, so the rules are tested without a window.

use std::collections::HashSet;

use lamina_core::CommitInfo;

/// The trailer keyword that opens the completion, before its separating space.
const KEYWORD: &str = "Co-authored-by:";

/// How many commits of loaded history are scanned for authors.
pub(crate) const SCAN_COMMITS: usize = 200;

/// How many suggestions the popup shows at once.
pub(crate) const MAX_SUGGESTIONS: usize = 6;

/// Someone a co-author trailer can name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoAuthor {
    pub name: String,
    pub email: String,
}

impl CoAuthor {
    /// The trailer text, `Name <email>`.
    pub(crate) fn label(&self) -> String {
        format!("{} <{}>", self.name, self.email)
    }
}

/// The trailer being typed, as byte offsets into the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrailerQuery {
    /// Start of the text a suggestion replaces, just after `Co-authored-by: `.
    pub start: usize,
    /// Cursor offset, the end of the typed text.
    pub end: usize,
    /// What was typed after the keyword.
    pub text: String,
}

/// The trailer at `cursor`, when the line it sits on starts with the keyword.
///
/// The keyword matches case-insensitively, and only at the start of a line: a
/// mention in the middle of prose is not a trailer. Once the typed text already
/// looks like a finished `Name <email>`, there is nothing to suggest; that also
/// keeps the popup from reopening right after a suggestion was accepted.
pub(crate) fn trailer_query(message: &str, cursor: usize) -> Option<TrailerQuery> {
    if cursor > message.len() || !message.is_char_boundary(cursor) {
        return None;
    }
    let line_start = message[..cursor]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let head = &message[line_start..cursor];
    let keyword = head.get(..KEYWORD.len())?;
    if !keyword.eq_ignore_ascii_case(KEYWORD) {
        return None;
    }
    let after = &head[KEYWORD.len()..];
    let spaces = after.len() - after.trim_start_matches(' ').len();
    if spaces == 0 {
        return None;
    }
    let text = &after[spaces..];
    if text.contains('<') {
        return None;
    }
    Some(TrailerQuery {
        start: line_start + KEYWORD.len() + spaces,
        end: cursor,
        text: text.to_owned(),
    })
}

/// The authors whose label matches every whitespace-separated term in `query`.
///
/// Matching is case-insensitive and over the whole `Name <email>` text, so
/// `jane`, `JANE@` and `jane example` all find the same person while the list
/// keeps the order it came in (most recent commit first).
pub(crate) fn filter<'a>(people: &'a [CoAuthor], query: &str) -> Vec<&'a CoAuthor> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .collect();
    people
        .iter()
        .filter(|person| {
            let label = person.label().to_lowercase();
            terms.iter().all(|term| label.contains(term.as_str()))
        })
        .take(MAX_SUGGESTIONS)
        .collect()
}

/// Authors of the newest `scanned` commits, de-duplicated by email.
///
/// The commit list is newest first, so the first appearance of an email is its
/// most recent use and decides the name. Commits without an author name or
/// email are skipped: they cannot become a trailer.
pub(crate) fn recent_authors<'a>(
    commits: impl IntoIterator<Item = &'a CommitInfo>,
    scanned: usize,
) -> Vec<CoAuthor> {
    let mut seen = HashSet::new();
    let mut people = Vec::new();
    for commit in commits.into_iter().take(scanned) {
        let name = commit.author_name.trim();
        let email = commit.author_email.trim();
        if name.is_empty() || email.is_empty() {
            continue;
        }
        if !seen.insert(email.to_lowercase()) {
            continue;
        }
        people.push(CoAuthor {
            name: name.to_owned(),
            email: email.to_owned(),
        });
    }
    people
}

/// The popup's state and the authors the repository offers.
#[derive(Debug, Default)]
pub(crate) struct CoAuthorState {
    people: Vec<CoAuthor>,
    completion: Option<Completion>,
}

/// One open completion: what it replaces and what it offers.
#[derive(Debug)]
pub(crate) struct Completion {
    query: TrailerQuery,
    matches: Vec<CoAuthor>,
    selected: usize,
}

impl Completion {
    pub(crate) fn matches(&self) -> &[CoAuthor] {
        &self.matches
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }
}

impl CoAuthorState {
    pub(crate) fn people(&self) -> &[CoAuthor] {
        &self.people
    }

    pub(crate) fn set_people(&mut self, people: Vec<CoAuthor>) {
        self.people = people;
    }

    pub(crate) fn is_open(&self) -> bool {
        self.completion.is_some()
    }

    pub(crate) fn open(&self) -> Option<&Completion> {
        self.completion.as_ref()
    }

    pub(crate) fn close(&mut self) {
        self.completion = None;
    }

    /// Offer suggestions for `query`, or close when nobody matches.
    pub(crate) fn offer(&mut self, query: TrailerQuery) {
        let matches: Vec<CoAuthor> = filter(&self.people, &query.text)
            .into_iter()
            .cloned()
            .collect();
        self.completion = (!matches.is_empty()).then_some(Completion {
            query,
            matches,
            selected: 0,
        });
    }

    /// The suggestion to insert, if the popup is open.
    pub(crate) fn selected(&self) -> Option<(TrailerQuery, CoAuthor)> {
        let completion = self.completion.as_ref()?;
        let person = completion.matches.get(completion.selected)?.clone();
        Some((completion.query.clone(), person))
    }

    /// Move the highlight, wrapping at both ends.
    pub(crate) fn move_selection(&mut self, delta: isize) {
        let Some(completion) = self.completion.as_mut() else {
            return;
        };
        let len = completion.matches.len() as isize;
        if len == 0 {
            return;
        }
        completion.selected = (completion.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// Put the highlight on `index`, for a click on that row.
    pub(crate) fn select(&mut self, index: usize) {
        if let Some(completion) = self.completion.as_mut()
            && index < completion.matches.len()
        {
            completion.selected = index;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, email: &str) -> CoAuthor {
        CoAuthor {
            name: name.to_owned(),
            email: email.to_owned(),
        }
    }

    fn people() -> Vec<CoAuthor> {
        vec![
            person("Jane Doe", "jane@example.com"),
            person("Janet Roe", "janet@example.org"),
            person("Yuki Tanaka", "yuki@example.jp"),
        ]
    }

    #[test]
    fn the_trailer_opens_at_the_start_of_a_line() {
        let message = "subject\n\nCo-authored-by: ja";
        let query = trailer_query(message, message.len()).expect("trailer");
        assert_eq!(query.text, "ja");
        assert_eq!(&message[query.start..query.end], "ja");

        let lower = "co-authored-by: ";
        assert_eq!(
            trailer_query(lower, lower.len()).map(|query| query.text),
            Some(String::new())
        );
        assert!(
            trailer_query("see Co-authored-by: ja", 19).is_none(),
            "a mention in the middle of a line is prose, not a trailer"
        );
    }

    #[test]
    fn the_keyword_needs_a_separating_space() {
        assert_eq!(trailer_query("Co-authored-by", 14), None);
        assert_eq!(trailer_query("Co-authored-by:", 15), None);
        let spaced = "Co-authored-by:   ja";
        let query = trailer_query(spaced, spaced.len()).expect("trailer");
        assert_eq!(query.text, "ja");
        assert_eq!(&spaced[query.start..query.end], "ja");
    }

    #[test]
    fn a_finished_trailer_offers_nothing() {
        let message = "Co-authored-by: Jane Doe <jane@example.com>";
        assert_eq!(trailer_query(message, message.len()), None);
    }

    #[test]
    fn a_cursor_inside_the_keyword_offers_nothing() {
        let message = "Co-authored-by: ja";
        assert_eq!(trailer_query(message, 3), None);
        let after_space = KEYWORD.len() + 1;
        assert_eq!(
            trailer_query(message, after_space),
            Some(TrailerQuery {
                start: after_space,
                end: after_space,
                text: String::new(),
            }),
            "a fresh trailer opens the whole list"
        );
    }

    #[test]
    fn suggestions_filter_by_typed_terms() {
        let people = people();
        assert_eq!(filter(&people, "").len(), 3);
        assert_eq!(filter(&people, "ja")[0].email, "jane@example.com");
        assert_eq!(filter(&people, "JANET").len(), 1);
        assert_eq!(filter(&people, "yuki example").len(), 1);
        assert!(
            filter(&people, "jane yuki").is_empty(),
            "every term must match"
        );
    }

    #[test]
    fn suggestions_stop_at_the_popup_limit() {
        let people: Vec<CoAuthor> = (0..MAX_SUGGESTIONS + 4)
            .map(|index| person(&format!("Person {index}"), "same@example.com"))
            .collect();
        assert_eq!(filter(&people, "").len(), MAX_SUGGESTIONS);
    }

    #[test]
    fn the_selection_wraps() {
        let mut state = CoAuthorState::default();
        state.set_people(people());
        state.offer(TrailerQuery {
            start: 0,
            end: 0,
            text: String::new(),
        });
        assert_eq!(
            state.selected().map(|(_, person)| person.name),
            Some("Jane Doe".to_owned())
        );
        state.move_selection(-1);
        assert_eq!(
            state.selected().map(|(_, person)| person.name),
            Some("Yuki Tanaka".to_owned())
        );
        state.move_selection(1);
        assert_eq!(
            state.selected().map(|(_, person)| person.name),
            Some("Jane Doe".to_owned())
        );
    }

    #[test]
    fn recent_authors_keep_the_most_recent_use_of_an_email() {
        let commits = vec![
            commit("Jane Doe", "jane@example.com"),
            commit("Jane D.", "jane@example.com"),
            commit("Yuki Tanaka", "yuki@example.jp"),
            commit("", "nobody@example.com"),
        ];
        let people = recent_authors(&commits, SCAN_COMMITS);
        assert_eq!(
            people,
            vec![
                person("Jane Doe", "jane@example.com"),
                person("Yuki Tanaka", "yuki@example.jp"),
            ]
        );
    }

    #[test]
    fn only_the_newest_commits_are_scanned() {
        let commits = vec![
            commit("First", "first@example.com"),
            commit("Second", "second@example.com"),
        ];
        assert_eq!(
            recent_authors(&commits, 1).len(),
            1,
            "the scan stops after the requested count"
        );
    }

    fn commit(name: &str, email: &str) -> CommitInfo {
        CommitInfo {
            id: lamina_core::Oid::from_hex(b"0123456789abcdef0123456789abcdef01234567")
                .expect("object id"),
            parents: Vec::new(),
            summary: String::new(),
            author_name: name.to_owned(),
            author_email: email.to_owned(),
            author_time: 0,
            committer_time: 0,
            shallow_boundary: false,
        }
    }
}
