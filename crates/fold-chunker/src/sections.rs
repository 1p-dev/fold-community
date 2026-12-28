//! Index format 2: a file cut into sections that each fit one embedding.
//!
//! - **Every line is in exactly one section.** Nothing overlaps and nothing
//!   but blank lines is left out: imports, constants and the end of a script
//!   are in a section like any function.
//! - **A section fits its embedding whole**, at most
//!   [`MAX_TEXT_SECTION_BYTES`] of prose or [`MAX_CODE_SECTION_BYTES`] of code.
//! - **A cut falls at the best line within reach:** a heading by its depth or
//!   the start of a function, then a line after a blank one, then any line.
//!   So a file about several things comes apart where its subjects do.
//! - **Cuts stay put.** Whether a line starts a section depends only on the
//!   text near it, never on a count from the top of the file, so an edit
//!   changes the sections around it and leaves the others word for word. That
//!   is what lets a changed file keep the summaries of its unchanged sections.
//!   (Content-defined chunking, as in rsync, with lines for bytes.)

use std::collections::VecDeque;
use std::ops::Range;

use tracing::debug;

use super::{floor_char_boundary, ChunkStrategy, ChunkerService, CodeChunk, MIN_CHUNK_BYTES};

/// The most a section of prose holds. Small, so one vector is about one
/// subject.
pub const MAX_TEXT_SECTION_BYTES: usize = 4_000;

/// The most a section of code, data or an unknown format holds. Under the
/// 12,288 bytes the indexer embeds, with room for the section's summary.
pub const MAX_CODE_SECTION_BYTES: usize = 11_000;

/// The worst rank a line can have; 1 is the best place to start a section.
const WORST_RANK: u8 = 9;

/// A line where a section may start.
struct Place {
    /// Index of the line, from 0.
    line: usize,
    /// The cost of every line before it.
    at: usize,
    /// Its rank first, then a hash of its text, so equally good lines are told
    /// apart by what they say and not by where they are.
    score: u64,
}

/// What every cut of one file reads.
struct Cutter {
    /// `before[i]` is the cost of the lines before line `i`; one entry more
    /// than there are lines.
    before: Vec<usize>,
    /// In line order.
    places: Vec<Place>,
    budget: usize,
}

impl ChunkerService {
    /// The most bytes one section of a file in `language` holds: the format's
    /// own limit, or `max_chunk_bytes` where that is lower.
    pub fn section_budget(&self, language: &str) -> usize {
        let limit = if is_prose(language, self.select_strategy(language)) {
            MAX_TEXT_SECTION_BYTES
        } else {
            MAX_CODE_SECTION_BYTES
        };
        limit.min(self.config.max_chunk_bytes).max(MIN_CHUNK_BYTES)
    }

    /// Cut content into sections (index format 2).
    ///
    /// Empty for a code or Markdown file under `min_chunk_lines` lines that
    /// fits one section: the caller indexes such a note as it stands.
    pub fn sections(&self, content: &str, language: &str) -> Vec<CodeChunk> {
        let strategy = self.select_strategy(language);
        let budget = self.section_budget(language);
        let prose = is_prose(language, strategy);
        let markdown = strategy == ChunkStrategy::HeadingBased;

        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        if matches!(
            strategy,
            ChunkStrategy::TreeSitter | ChunkStrategy::HeadingBased
        ) && lines.len() < self.config.min_chunk_lines
            && content.len() <= budget
        {
            return Vec::new();
        }

        // Where each line starts in the content, and what it costs. In code a
        // line costs a share of the budget however short it is, so the one
        // budget also keeps a section within `max_chunk_lines`.
        let floor = if prose {
            1
        } else {
            (budget / self.config.max_chunk_lines.max(1)).max(1)
        };
        let mut starts = Vec::with_capacity(lines.len() + 1);
        let mut before = Vec::with_capacity(lines.len() + 1);
        let (mut offset, mut cost) = (0, 0);
        for line in &lines {
            starts.push(offset);
            before.push(cost);
            offset += line.len();
            cost += line.len().max(floor);
        }
        starts.push(offset);
        before.push(cost);

        let ranks = if prose {
            prose_ranks(&lines, markdown)
        } else if cost > budget {
            let nodes = match strategy {
                ChunkStrategy::TreeSitter => {
                    self.parse_nodes(content, language).unwrap_or_default()
                }
                _ => Vec::new(),
            };
            code_ranks(&lines, &node_starts(&lines, &nodes))
        } else {
            // One section: nothing to choose, so nothing to parse.
            vec![None; lines.len()]
        };

        let places = ranks
            .iter()
            .enumerate()
            .filter_map(|(line, rank)| {
                rank.map(|rank| Place {
                    line,
                    at: before[line],
                    score: (u64::from(WORST_RANK + 1 - rank) << 56)
                        | (fingerprint(&lines, line) >> 8),
                })
            })
            .collect();
        let cutter = Cutter {
            before,
            places,
            budget,
        };

        let mut sections = Vec::new();
        for range in cutter.ranges() {
            let from = starts[range.start];
            let text = content[from..starts[range.end]].trim_end();
            if text.is_empty() {
                continue;
            }
            let heading = range
                .clone()
                .filter(|_| markdown)
                .find_map(|line| heading(lines[line]).filter(|_| ranks[line] < Some(7)));
            let (node_type, node_name) = match heading {
                Some((depth, name)) => (format!("h{depth}"), Some(name.to_string())),
                None if prose => ("text".to_string(), None),
                None => ("section".to_string(), None),
            };
            let pieces = pieces(text, budget);
            let whole = pieces.len() == 1;
            for (part, (offset, piece)) in pieces.into_iter().enumerate() {
                sections.push(CodeChunk {
                    content: piece.to_string(),
                    node_type: if whole {
                        node_type.clone()
                    } else {
                        format!("{node_type}_part{}", part + 1)
                    },
                    node_name: node_name.clone(),
                    start_line: range.start + 1,
                    end_line: range.end,
                    start_byte: from + offset,
                    end_byte: from + offset + piece.len(),
                });
            }
        }
        debug!(
            language = %language,
            size = content.len(),
            sections = sections.len(),
            budget,
            "Content cut into sections"
        );
        sections
    }
}

/// Whether a file reads as prose: cut small, at headings and paragraphs.
fn is_prose(language: &str, strategy: ChunkStrategy) -> bool {
    match strategy {
        ChunkStrategy::HeadingBased
        | ChunkStrategy::SemanticText
        | ChunkStrategy::ParagraphBased => true,
        ChunkStrategy::TreeSitter | ChunkStrategy::LineBased => language == "rst",
    }
}

impl Cutter {
    /// The sections as ranges of lines, in order, covering every line once.
    /// Each costs at most the budget, unless it is one line that costs more.
    fn ranges(&self) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let lines = self.before.len() - 1;
        if lines > 0 {
            self.split(0..lines, self.budget / 3, &mut ranges);
        }
        ranges
    }

    /// Cut a range at every line that is the best within `reach` either side.
    /// What is still over the budget is cut again with half the reach.
    fn split(&self, range: Range<usize>, reach: usize, ranges: &mut Vec<Range<usize>>) {
        let cost = self.before[range.end] - self.before[range.start];
        if cost <= self.budget || range.len() == 1 {
            ranges.push(range);
            return;
        }
        let places = self.places_in(range.start + 1..range.end);
        if places.is_empty() || reach < self.budget / 24 {
            self.split_by_size(range, ranges);
            return;
        }
        let (from, to) = (self.before[range.start], self.before[range.end]);
        let mut start = range.start;
        for cut in best_places(places, from, to, reach) {
            self.split(start..cut, reach / 2, ranges);
            start = cut;
        }
        self.split(start..range.end, reach / 2, ranges);
    }

    /// The last resort, where the good lines lie too close together to choose
    /// among: from the start, fill each section up to its best-ranked line,
    /// the furthest of equals.
    fn split_by_size(&self, range: Range<usize>, ranges: &mut Vec<Range<usize>>) {
        let mut start = range.start;
        while start < range.end {
            let limit = self.before[start] + self.budget;
            // The first line that no longer fits; a line too big to fit alone
            // still gets a section of its own.
            let full = (self.before.partition_point(|&cost| cost <= limit) - 1)
                .clamp(start + 1, range.end);
            let cut = if full == range.end {
                full
            } else {
                self.places_in(start + 1..full + 1)
                    .iter()
                    .max_by_key(|place| (place.score >> 56, place.line))
                    .map_or(full, |place| place.line)
            };
            ranges.push(start..cut);
            start = cut;
        }
    }

    fn places_in(&self, lines: Range<usize>) -> &[Place] {
        let from = self.places.partition_point(|p| p.line < lines.start);
        let to = self.places.partition_point(|p| p.line < lines.end);
        &self.places[from..to]
    }
}

/// The lines that score higher than every place within `reach` before them and
/// at least as high as every one within `reach` after, and that lie further
/// than `reach` from both ends of the range (`from` and `to`).
fn best_places(places: &[Place], from: usize, to: usize, reach: usize) -> Vec<usize> {
    let earlier = best_passed(places.iter(), reach);
    let later = best_passed(places.iter().rev(), reach);
    places
        .iter()
        .zip(earlier.iter().zip(later.iter().rev()))
        .filter(|(place, (&earlier, &later))| {
            place.at - from > reach
                && to - place.at > reach
                && place.score > earlier
                && place.score >= later
        })
        .map(|(place, _)| place.line)
        .collect()
}

/// For each place, the best score among those already passed within `reach` of
/// it. The queue holds falling scores, so this is linear in the places.
fn best_passed<'a>(places: impl Iterator<Item = &'a Place>, reach: usize) -> Vec<u64> {
    let mut passed: VecDeque<&Place> = VecDeque::new();
    let mut best = Vec::new();
    for place in places {
        while passed
            .front()
            .is_some_and(|other| other.at.abs_diff(place.at) > reach)
        {
            passed.pop_front();
        }
        best.push(passed.front().map_or(0, |other| other.score));
        while passed
            .back()
            .is_some_and(|other| other.score <= place.score)
        {
            passed.pop_back();
        }
        passed.push_back(place);
    }
    best
}

/// FNV-1a over a line and the two after it. A fixed hash, so the same text is
/// cut the same way by every build; three lines, so a heading that repeats
/// through a file is told apart by what follows it.
fn fingerprint(lines: &[&str], line: usize) -> u64 {
    lines[line..(line + 3).min(lines.len())]
        .iter()
        .flat_map(|line| line.trim_end().bytes().chain([b'\n']))
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Rank the lines of a text: a heading by its depth (1 to 6), then the start
/// of a paragraph (7), any other line (8), and a line in a code fence (9),
/// where a `#` is a comment. A blank line starts nothing.
fn prose_ranks(lines: &[&str], markdown: bool) -> Vec<Option<u8>> {
    let mut fence: Option<(u8, usize)> = None;
    let mut after_blank = true;
    let mut ranks = Vec::with_capacity(lines.len());
    for line in lines {
        if line.trim().is_empty() {
            after_blank = true;
            ranks.push(None);
            continue;
        }
        let starts_paragraph = std::mem::replace(&mut after_blank, false);
        let marker = if markdown { fence_marker(line) } else { None };
        if let Some((mark, length)) = fence {
            if marker.is_some_and(|m| m.mark == mark && m.length >= length && m.bare) {
                fence = None;
            }
            ranks.push(Some(WORST_RANK));
            continue;
        }
        if let Some(marker) = marker {
            fence = Some((marker.mark, marker.length));
        }
        ranks.push(Some(match heading(line).filter(|_| markdown) {
            Some((depth, _)) => depth,
            None if starts_paragraph => 7,
            None => 8,
        }));
    }
    ranks
}

/// Rank the lines of code: where a function, class or the like starts (1),
/// then a line after a blank one, at the margin (2), one step in (3) or
/// deeper (4), then any other line by the same three depths (5 to 7), and a
/// line that only closes something (8).
fn code_ranks(lines: &[&str], node_starts: &[bool]) -> Vec<Option<u8>> {
    let mut after_blank = true;
    let mut ranks = Vec::with_capacity(lines.len());
    for (line, starts_node) in lines.iter().zip(node_starts) {
        let text = line.trim();
        if text.is_empty() {
            after_blank = true;
            ranks.push(None);
            continue;
        }
        let starts_block = std::mem::replace(&mut after_blank, false);
        let closes = text.starts_with(['}', ')', ']']) || text.starts_with("</") || text == "end";
        ranks.push(Some(if *starts_node {
            1
        } else if closes {
            8
        } else {
            let indent = line.len() - line.trim_start().len();
            let depth = match indent {
                0 => 0,
                1..=4 if !line.starts_with("\t\t") => 1,
                _ => 2,
            };
            depth + if starts_block { 2 } else { 5 }
        }));
    }
    ranks
}

/// The lines where the parsed nodes start, each taken up to the comment or
/// attributes written right above it.
fn node_starts(lines: &[&str], nodes: &[CodeChunk]) -> Vec<bool> {
    let mut starts = vec![false; lines.len()];
    // The first line after the previous node.
    let mut free = 0;
    for node in nodes {
        let mut line = node.start_line - 1;
        while line > free && !lines[line - 1].trim().is_empty() {
            line -= 1;
        }
        if line >= free {
            starts[line] = true;
        }
        free = free.max(node.end_line);
    }
    starts
}

/// A line that opens or closes a code fence.
struct FenceMarker {
    mark: u8,
    length: usize,
    /// Nothing follows the marks, so the line can close a fence.
    bare: bool,
}

/// CommonMark's rule: three or more backticks or tildes, indented by at most
/// three spaces. Backticks followed by more backticks are inline code.
fn fence_marker(line: &str) -> Option<FenceMarker> {
    let text = unindented(line)?;
    let mark = *text.as_bytes().first()?;
    if mark != b'`' && mark != b'~' {
        return None;
    }
    let length = text.bytes().take_while(|&byte| byte == mark).count();
    let rest = &text[length..];
    (length >= 3 && !(mark == b'`' && rest.contains('`'))).then(|| FenceMarker {
        mark,
        length,
        bare: rest.trim().is_empty(),
    })
}

/// The depth (1 to 6) and text of a Markdown heading.
fn heading(line: &str) -> Option<(u8, &str)> {
    let text = unindented(line)?;
    let depth = text.bytes().take_while(|&byte| byte == b'#').count();
    let name = &text[depth..];
    ((1..=6).contains(&depth) && (name.is_empty() || name.starts_with(char::is_whitespace)))
        .then(|| (depth as u8, name.trim()))
}

/// The line without its indent, or `None` when it is indented enough to be
/// something else in Markdown.
fn unindented(line: &str) -> Option<&str> {
    let text = line.trim_start_matches(' ');
    (line.len() - text.len() <= 3).then_some(text)
}

/// Text cut into pieces of at most `budget` bytes that together are the whole
/// text. Only one very long line is ever cut here. Each cut falls after the
/// last space of its piece, or between two characters when the second half of
/// the piece has no space.
fn pieces(text: &str, budget: usize) -> Vec<(usize, &str)> {
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = floor_char_boundary(text, start + budget);
        if end < text.len() {
            let spaces = text[start..end].char_indices().rev();
            if let Some((at, space)) = spaces
                .take_while(|(at, _)| *at >= budget / 2)
                .find(|(_, c)| c.is_whitespace())
            {
                end = start + at + space.len_utf8();
            }
        }
        pieces.push((start, &text[start..end]));
        start = end;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChunkerConfig;

    fn cut(text: &str, language: &str) -> Vec<CodeChunk> {
        ChunkerService::new().sections(text, language)
    }

    fn texts(sections: &[CodeChunk]) -> Vec<&str> {
        sections.iter().map(|s| s.content.as_str()).collect()
    }

    /// The promise of the format, for any text: sections come in order, none
    /// overlaps, only white space is between them, each fits its budget, and
    /// each one's line numbers and offsets lead to its text.
    fn assert_whole(text: &str, language: &str, service: &ChunkerService) {
        let budget = service.section_budget(language);
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut at = 0;
        let mut last_line = 0;
        for section in service.sections(text, language) {
            assert!(section.start_byte >= at, "{language}: sections overlap");
            assert!(
                text[at..section.start_byte].trim().is_empty(),
                "{language}: text left out: {:?}",
                &text[at..section.start_byte]
            );
            assert_eq!(text[section.start_byte..section.end_byte], section.content);
            assert!(section.content.len() <= budget, "{language}: over budget");
            assert!(!section.content.trim().is_empty());
            assert!(section.start_line >= last_line && section.end_line >= section.start_line);
            assert!(lines[section.start_line - 1..section.end_line]
                .concat()
                .contains(&section.content));
            at = section.end_byte;
            last_line = section.start_line;
        }
        assert!(
            text[at..].trim().is_empty(),
            "{language}: the end was left out"
        );
    }

    #[test]
    fn nothing_is_left_out_or_repeated_whatever_the_text() {
        let long = "x".repeat(30_000);
        let texts = [
            "\n".repeat(5_000),
            "the same line\n".repeat(4_000),
            "}\n".repeat(4_000),
            format!("before\n{long}\n\n\n\nafter\n{long}{long}"),
            format!("{}\r\n", "windows line\r\n\r\n".repeat(3_000)),
            "\u{4e2d}".repeat(40_000),
            "\u{1f600} \u{e9}t\u{e9}\n".repeat(5_000),
            format!("```\n{}", "# never closed\n".repeat(3_000)),
            format!("# One heading\n{}", "word ".repeat(9_000)),
            (0..3_000)
                .map(|i| format!("## Part {i}\n"))
                .collect::<String>(),
            (0..900)
                .map(|i| format!("fn f{i}() {{\n    g({i});\n}}\n\n"))
                .collect::<String>(),
        ];
        let tight = ChunkerService::with_config(ChunkerConfig {
            max_chunk_bytes: 1,
            ..Default::default()
        });
        for text in &texts {
            for language in ["markdown", "text", "rst", "rust", "json", "html", "csv"] {
                assert_whole(text, language, &ChunkerService::new());
                assert_whole(text, language, &tight);
            }
        }
    }

    #[test]
    fn a_file_of_several_decisions_comes_apart_at_its_headings() {
        let decision = |i: usize| {
            let why = format!("Reason {i} is given here, in a sentence of its own.\n").repeat(18);
            format!("## Decision {i}\n\n{why}\n")
        };
        let text: String = (1..=7).map(decision).collect();
        assert!(text.len() < 8_000);

        let sections = cut(&text, "markdown");
        assert!(sections.len() >= 2, "{} sections", sections.len());
        for section in &sections {
            assert!(section.content.starts_with("## Decision "));
            assert_eq!(section.node_type, "h2");
            assert!(section.content.len() <= MAX_TEXT_SECTION_BYTES);
        }
    }

    #[test]
    fn long_topics_each_get_a_section_and_a_small_file_stays_one() {
        let topic = |i: usize| {
            let line = format!("What topic {i} says, line after line.\n");
            format!("## Topic {i}\n\n{}\n", line.repeat(70))
        };
        let text: String = (0..9).map(topic).collect();
        let sections = cut(&text, "markdown");
        let names: Vec<_> = sections.iter().map(|s| s.node_name.clone()).collect();
        let expected: Vec<_> = (0..9).map(|i| Some(format!("Topic {i}"))).collect();
        assert_eq!(names, expected);

        let small = "# Note\n\nOne thing.\n\n## More\n\nAnother.\n";
        assert_eq!(texts(&cut(small, "markdown")), [small.trim_end()]);
    }

    #[test]
    fn a_comment_in_a_code_fence_is_not_a_heading() {
        let block = |i: usize| {
            format!(
                "```bash\n# install step {i}\n{}```\n",
                "run --this\n".repeat(200)
            )
        };
        let text = format!("## Build\n\n{}\n## Run\n\n{}\n", block(1), block(2));
        let sections = cut(&text, "markdown");
        assert_eq!(sections.len(), 2);
        assert!(sections[1].content.starts_with("## Run"));

        assert_eq!(heading("#!/bin/sh"), None);
        assert_eq!(heading("    # indented code"), None);
        assert_eq!(heading("####### seven"), None);
        assert_eq!(heading("### Three "), Some((3, "Three")));
        assert!(fence_marker("```inline``` code").is_none());
        assert!(fence_marker("~~~").is_some_and(|m| m.bare));
    }

    #[test]
    fn code_is_cut_where_functions_start_and_keeps_its_first_and_last_lines() {
        let mut code = String::from("use std::fmt;\n\nconst LIMIT: usize = 3;\n\n");
        for i in 0..60 {
            code.push_str(&format!("/// Adds up batch {i}.\nfn add_{i}() {{\n"));
            code.push_str(&"    total += next();\n".repeat(20));
            code.push_str("}\n\n");
        }
        code.push_str("// the last word\n");

        let sections = cut(&code, "rust");
        assert!(sections.len() >= 2);
        assert!(sections[0].content.starts_with("use std::fmt;"));
        assert!(sections
            .last()
            .unwrap()
            .content
            .ends_with("// the last word"));
        for section in &sections[1..] {
            assert!(
                section.content.starts_with("/// Adds up batch "),
                "cut inside a function: {:?}",
                section.content.lines().next()
            );
        }
        for section in &sections {
            assert!(section.content.len() <= MAX_CODE_SECTION_BYTES);
            assert!(section.end_line - section.start_line < 500);
        }
    }

    #[test]
    fn short_lines_of_code_are_still_held_to_the_line_limit() {
        let code = "a();\n".repeat(2_000);
        assert!(code.len() < MAX_CODE_SECTION_BYTES);
        let sections = cut(&code, "fish");
        assert!(sections.len() >= 4, "{} sections", sections.len());
        assert!(sections.iter().all(|s| s.end_line - s.start_line < 500));
    }

    #[test]
    fn an_edit_changes_the_sections_around_it_only() {
        let line = |i: usize| match i {
            i if i % 40 == 0 => format!("## Part {}\n", i * 7),
            i if i % 9 == 0 => "\n".to_string(),
            i => format!(
                "Line {i} says something, with figure {}.\n",
                i * 7_919 % 10_007
            ),
        };
        let before: Vec<String> = (0..2_000).map(line).collect();
        for language in ["markdown", "text", "csv"] {
            let old = cut(&before.concat(), language);
            assert!(old.len() > 6, "{language}: {} sections", old.len());
            for at in [0, 500, 999, 1_601, 1_999] {
                let mut added = before.clone();
                added.insert(at, "One more line.\n".to_string());
                let mut removed = before.clone();
                removed.remove(at);
                for after in [added, removed] {
                    let new = cut(&after.concat(), language);
                    let changed = new
                        .iter()
                        .filter(|s| !old.iter().any(|o| o.content == s.content))
                        .count();
                    assert!(changed <= 4, "{language}, line {at}: {changed} changed");
                }
            }
        }
    }

    #[test]
    fn one_long_line_is_cut_at_spaces_into_pieces_that_make_it_up() {
        let line = "word ".repeat(5_000);
        let sections = cut(&line, "text");
        assert!(sections.len() >= 6);
        assert_eq!(texts(&sections).concat(), line.trim_end());
        assert!(sections[..sections.len() - 1]
            .iter()
            .all(|s| s.content.ends_with(' ')));
        assert!(sections
            .iter()
            .all(|s| (s.start_line, s.end_line) == (1, 1)));
        assert_eq!(sections[1].node_type, "text_part2");
    }

    #[test]
    fn a_note_of_a_line_or_two_is_left_to_the_caller() {
        assert!(cut("One line.", "markdown").is_empty());
        assert!(cut("export * from \"./a\";\n", "typescript").is_empty());
        assert!(cut("", "text").is_empty());
        // Plain text had a chunk however short it was, and keeps it.
        assert_eq!(texts(&cut("One line.", "text")), ["One line."]);
        // Two lines too big for one vector are cut like any other.
        let text = format!("{}\nend\n", "word ".repeat(2_000));
        assert!(cut(&text, "markdown").len() >= 3);
    }

    #[test]
    fn the_byte_setting_only_makes_sections_smaller() {
        let service = |max_chunk_bytes| {
            ChunkerService::with_config(ChunkerConfig {
                max_chunk_bytes,
                ..Default::default()
            })
        };
        assert_eq!(service(16_000).section_budget("rust"), 11_000);
        assert_eq!(service(16_000).section_budget("markdown"), 4_000);
        assert_eq!(service(100_000).section_budget("rust"), 11_000);
        assert_eq!(service(3_000).section_budget("rust"), 3_000);
        assert_eq!(service(3_000).section_budget("text"), 3_000);
        assert_eq!(service(1).section_budget("text"), MIN_CHUNK_BYTES);
    }
}
