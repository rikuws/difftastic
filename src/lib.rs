//! Stable Rust API for calling difftastic directly.
//!
//! The API accepts source text rather than paths to temporary files, runs
//! difftastic's structural diff pipeline, and returns typed line/change data.
//! Line numbers and change columns are zero-based, matching difftastic's JSON
//! display.
//!
//! ```no_run
//! use difftastic::{diff_texts, DifftasticOptions};
//!
//! # fn example(old_text: &str, new_text: &str) -> Result<(), difftastic::DifftasticError> {
//! let diff = diff_texts(
//!     "src/review.rs",
//!     old_text,
//!     "src/review.rs",
//!     new_text,
//!     &DifftasticOptions::default(),
//! )?;
//!
//! for chunk in diff.chunks {
//!     for line in chunk.lines {
//!         if let Some(rhs) = line.rhs {
//!             eprintln!("changed RHS line {}", rhs.line_number);
//!         }
//!     }
//! }
//! # Ok(())
//! # }
//! ```

// Keep these crate-level lints aligned with the binary crate. This library
// compiles the same internal modules so the callable API can reuse the CLI's
// implementation.
#![allow(renamed_and_removed_lints)]
#![allow(clippy::type_complexity)]
#![allow(clippy::comparison_to_empty)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::if_same_then_else)]
#![allow(clippy::mutable_key_type)]
#![allow(unknown_lints)]
#![allow(clippy::manual_unwrap_or_default)]
#![allow(clippy::implicit_saturating_sub)]
#![allow(clippy::needless_as_bytes)]
#![allow(dead_code)]
#![warn(clippy::str_to_string)]
#![warn(clippy::string_to_string)]
#![warn(clippy::todo)]
#![warn(clippy::dbg_macro)]

mod conflicts;
mod constants;
mod core;
mod diff;
mod display;
mod exit_codes;
mod files;
mod gitattributes;
mod hash;
mod line_parser;
mod lines;
mod options;
mod parse;
mod summary;
mod version;
mod words;

#[macro_use]
extern crate log;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use line_numbers::LineNumber;

use crate::display::context::all_matched_lines_filled;
use crate::display::hunks::matched_lines_indexes_for_hunk;
use crate::display::side_by_side::lines_with_novel;
use crate::options::{
    DiffOptions, DisplayOptions, FileArgument, DEFAULT_BYTE_LIMIT, DEFAULT_GRAPH_LIMIT,
};
use crate::parse::guess_language::{language_name, language_override_from_name, LanguageOverride};
#[cfg(test)]
use crate::parse::syntax;
use crate::parse::syntax::{AtomKind, MatchKind, MatchedPos, StringKind, TokenKind};
use crate::summary::{DiffResult, FileContent, FileFormat};

/// Options for [`diff_texts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticOptions {
    /// Optional language name, such as `"Rust"` or `"TypeScript"`.
    ///
    /// If this is omitted, difftastic guesses from `new_path`, shebangs, editor
    /// mode comments, and file contents. If it is set to an unsupported value,
    /// the result falls back to text diffing and [`DifftasticDiff::fallback`]
    /// explains why.
    pub language_hint: Option<String>,
    /// Number of unchanged context lines to include around changed lines.
    pub context_lines: usize,
    /// Maximum source byte length per side before falling back to text diffing.
    pub byte_limit: usize,
    /// Maximum graph size before falling back to text diffing.
    pub graph_limit: usize,
}

impl Default for DifftasticOptions {
    fn default() -> Self {
        Self {
            language_hint: None,
            context_lines: DisplayOptions::default().num_context_lines as usize,
            byte_limit: DEFAULT_BYTE_LIMIT,
            graph_limit: DEFAULT_GRAPH_LIMIT,
        }
    }
}

/// A typed structural diff for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticDiff {
    pub path: String,
    pub previous_path: Option<String>,
    pub language: Option<String>,
    pub status: DifftasticStatus,
    /// Zero-based line alignment for the whole diff.
    pub aligned_lines: Vec<(Option<u32>, Option<u32>)>,
    pub chunks: Vec<DifftasticChunk>,
    pub operations: Vec<DifftasticOperationSummary>,
    /// Present when difftastic used text diffing instead of a supported parser.
    pub fallback: Option<DifftasticFallback>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticOperationSummary {
    pub kind: DifftasticOperationKind,
    pub lhs_line_range: Option<DifftasticLineRange>,
    pub rhs_line_range: Option<DifftasticLineRange>,
    pub changed_line_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DifftasticOperationKind {
    Created,
    Deleted,
    Modified,
    MovedOrReordered,
    ImportOnly,
    FallbackText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DifftasticLineRange {
    /// Zero-based start line, inclusive.
    pub start_line: u32,
    /// Zero-based end line, inclusive.
    pub end_line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticChunk {
    pub lines: Vec<DifftasticLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticLine {
    pub lhs: Option<DifftasticSide>,
    pub rhs: Option<DifftasticSide>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticSide {
    /// Zero-based line number.
    pub line_number: u32,
    pub changes: Vec<DifftasticChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticChange {
    /// Zero-based start column in bytes.
    pub start: u32,
    /// Zero-based end column in bytes.
    pub end: u32,
    pub content: String,
    pub highlight: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DifftasticStatus {
    Unchanged,
    Changed,
    Created,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifftasticFallback {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DifftasticError {
    OptionValueTooLarge {
        option: &'static str,
        value: usize,
        max: usize,
    },
}

impl fmt::Display for DifftasticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OptionValueTooLarge { option, value, max } => {
                write!(f, "{option} value {value} exceeds maximum {max}")
            }
        }
    }
}

impl std::error::Error for DifftasticError {}

/// Diff two text buffers without spawning the `difft` binary.
///
/// `old_path` and `new_path` are used only for display metadata and language
/// detection; callers do not need to create temporary files. Returned line
/// numbers and change columns are zero-based.
pub fn diff_texts(
    old_path: &str,
    old_text: &str,
    new_path: &str,
    new_text: &str,
    options: &DifftasticOptions,
) -> Result<DifftasticDiff, DifftasticError> {
    let context_lines =
        u32::try_from(options.context_lines).map_err(|_| DifftasticError::OptionValueTooLarge {
            option: "context_lines",
            value: options.context_lines,
            max: u32::MAX as usize,
        })?;

    let display_path = display_path(old_path, new_path).to_owned();
    let previous_path = previous_path(old_path, &display_path);

    let mut lhs_src = old_text.to_owned();
    let mut rhs_src = new_text.to_owned();
    ensure_trailing_newline(&mut lhs_src);
    ensure_trailing_newline(&mut rhs_src);

    let (overrides, fallback_override) = language_overrides(options.language_hint.as_deref());
    let lhs_path = file_argument_for_text(old_path, &lhs_src, &rhs_src);
    let rhs_path = file_argument_for_text(new_path, &rhs_src, &lhs_src);

    let mut display_options = DisplayOptions::default();
    display_options.num_context_lines = context_lines;

    let diff_options = DiffOptions {
        byte_limit: options.byte_limit,
        graph_limit: options.graph_limit,
        ..DiffOptions::default()
    };

    let summary = core::diff_file_content(
        &display_path,
        None,
        &lhs_path,
        &rhs_path,
        &lhs_src,
        &rhs_src,
        &display_options,
        &diff_options,
        false,
        &overrides,
    );

    Ok(diff_from_summary(
        &summary,
        previous_path,
        fallback_override,
        options.context_lines,
    ))
}

fn display_path<'a>(old_path: &'a str, new_path: &'a str) -> &'a str {
    if !new_path.is_empty() && new_path != "/dev/null" {
        new_path
    } else {
        old_path
    }
}

fn previous_path(old_path: &str, display_path: &str) -> Option<String> {
    if old_path.is_empty() || old_path == "/dev/null" || old_path == display_path {
        None
    } else {
        Some(old_path.to_owned())
    }
}

fn ensure_trailing_newline(src: &mut String) {
    if !src.is_empty() && !src.ends_with('\n') {
        src.push('\n');
    }
}

fn file_argument_for_text(path: &str, this_src: &str, other_src: &str) -> FileArgument {
    if this_src.is_empty() && !other_src.is_empty() {
        FileArgument::DevNull
    } else {
        FileArgument::NamedPath(PathBuf::from(path))
    }
}

fn language_overrides(
    language_hint: Option<&str>,
) -> (Vec<(LanguageOverride, Vec<glob::Pattern>)>, Option<String>) {
    let Some(language_hint) = language_hint.map(str::trim).filter(|hint| !hint.is_empty()) else {
        return (vec![], None);
    };

    let all_paths = vec![glob::Pattern::new("*").expect("glob pattern should be valid")];
    match language_override_from_name(language_hint) {
        Some(language_override @ LanguageOverride::Language(_)) => {
            (vec![(language_override, all_paths)], None)
        }
        Some(LanguageOverride::PlainText) => (
            vec![(LanguageOverride::PlainText, all_paths)],
            Some("plain text requested by language_hint".to_owned()),
        ),
        None => (
            vec![(LanguageOverride::PlainText, all_paths)],
            Some(format!("unsupported language hint: {language_hint}")),
        ),
    }
}

fn diff_from_summary(
    summary: &DiffResult,
    previous_path: Option<String>,
    fallback_override: Option<String>,
    context_lines: usize,
) -> DifftasticDiff {
    let status = status(summary);
    let fallback = fallback(summary, fallback_override);
    let language = language(summary);

    let (aligned_lines, chunks, lhs_src, rhs_src) = match (&summary.lhs_src, &summary.rhs_src) {
        (FileContent::Text(lhs_src), FileContent::Text(rhs_src)) => {
            if status == DifftasticStatus::Created {
                let (aligned_lines, chunks) = one_sided_file_chunks(rhs_src, true);
                (
                    aligned_lines,
                    chunks,
                    Some(lhs_src.as_str()),
                    Some(rhs_src.as_str()),
                )
            } else if status == DifftasticStatus::Deleted {
                let (aligned_lines, chunks) = one_sided_file_chunks(lhs_src, false);
                (
                    aligned_lines,
                    chunks,
                    Some(lhs_src.as_str()),
                    Some(rhs_src.as_str()),
                )
            } else {
                let (aligned_lines, chunks) =
                    changed_chunks(summary, lhs_src, rhs_src, context_lines);
                (
                    aligned_lines,
                    chunks,
                    Some(lhs_src.as_str()),
                    Some(rhs_src.as_str()),
                )
            }
        }
        _ => (vec![], vec![], None, None),
    };
    let operations = operation_summaries(
        status,
        fallback.as_ref(),
        chunks.as_slice(),
        lhs_src,
        rhs_src,
    );

    DifftasticDiff {
        path: summary.display_path.clone(),
        previous_path,
        language,
        status,
        aligned_lines,
        chunks,
        operations,
        fallback,
    }
}

fn language(summary: &DiffResult) -> Option<String> {
    match &summary.file_format {
        FileFormat::SupportedLanguage(language) => Some(language_name(*language).to_owned()),
        FileFormat::PlainText | FileFormat::TextFallback { .. } | FileFormat::Binary => None,
    }
}

fn fallback(summary: &DiffResult, fallback_override: Option<String>) -> Option<DifftasticFallback> {
    if let Some(reason) = fallback_override {
        return Some(DifftasticFallback { reason });
    }

    match &summary.file_format {
        FileFormat::TextFallback { reason } => Some(DifftasticFallback {
            reason: reason.clone(),
        }),
        FileFormat::PlainText => Some(DifftasticFallback {
            reason: "unsupported language".to_owned(),
        }),
        FileFormat::Binary => Some(DifftasticFallback {
            reason: "binary content".to_owned(),
        }),
        FileFormat::SupportedLanguage(_) => None,
    }
}

fn status(summary: &DiffResult) -> DifftasticStatus {
    match (&summary.lhs_src, &summary.rhs_src) {
        (FileContent::Text(lhs_src), FileContent::Text(rhs_src)) => {
            if summary.has_byte_changes.is_none() || !summary.has_syntactic_changes {
                DifftasticStatus::Unchanged
            } else if lhs_src.is_empty() {
                DifftasticStatus::Created
            } else if rhs_src.is_empty() {
                DifftasticStatus::Deleted
            } else {
                DifftasticStatus::Changed
            }
        }
        (FileContent::Binary, FileContent::Binary) => {
            if summary.has_byte_changes.is_some() {
                DifftasticStatus::Changed
            } else {
                DifftasticStatus::Unchanged
            }
        }
        (FileContent::Text(_), FileContent::Binary)
        | (FileContent::Binary, FileContent::Text(_)) => DifftasticStatus::Changed,
    }
}

fn changed_chunks(
    summary: &DiffResult,
    lhs_src: &str,
    rhs_src: &str,
    context_lines: usize,
) -> (Vec<(Option<u32>, Option<u32>)>, Vec<DifftasticChunk>) {
    if !summary.has_syntactic_changes {
        return (vec![], vec![]);
    }

    let lhs_lines = lhs_src.split('\n').collect::<Vec<&str>>();
    let rhs_lines = rhs_src.split('\n').collect::<Vec<&str>>();

    let matched_lines = all_matched_lines_filled(
        &summary.lhs_positions,
        &summary.rhs_positions,
        &lhs_lines,
        &rhs_lines,
    );
    let aligned_lines = matched_lines
        .iter()
        .map(|(lhs, rhs)| (lhs.map(|line| line.0), rhs.map(|line| line.0)))
        .collect();

    let (lhs_lines_with_novel, rhs_lines_with_novel) =
        lines_with_novel(&summary.lhs_positions, &summary.rhs_positions);

    let mut chunks = Vec::with_capacity(summary.hunks.len());
    for hunk in &summary.hunks {
        let (start_i, end_i) = matched_lines_indexes_for_hunk(&matched_lines, hunk, context_lines);
        let mut lines = BTreeMap::new();

        for (lhs_line_num, rhs_line_num) in &matched_lines[start_i..end_i] {
            let lhs_has_novel = lhs_line_num
                .map(|line| lhs_lines_with_novel.contains(&line))
                .unwrap_or(false);
            let rhs_has_novel = rhs_line_num
                .map(|line| rhs_lines_with_novel.contains(&line))
                .unwrap_or(false);

            if context_lines == 0 && !lhs_has_novel && !rhs_has_novel {
                continue;
            }

            lines
                .entry((lhs_line_num.map(|l| l.0), rhs_line_num.map(|l| l.0)))
                .or_insert_with(|| DifftasticLine {
                    lhs: lhs_line_num
                        .map(|line| side_for_line(line, &lhs_lines, &summary.lhs_positions)),
                    rhs: rhs_line_num
                        .map(|line| side_for_line(line, &rhs_lines, &summary.rhs_positions)),
                });
        }

        chunks.push(DifftasticChunk {
            lines: lines.into_values().collect(),
        });
    }

    (aligned_lines, chunks)
}

fn one_sided_file_chunks(
    src: &str,
    rhs: bool,
) -> (Vec<(Option<u32>, Option<u32>)>, Vec<DifftasticChunk>) {
    let lines = source_lines_without_final_terminator(src);
    let mut aligned_lines = Vec::with_capacity(lines.len());
    let mut chunk_lines = Vec::with_capacity(lines.len());

    for (idx, line) in lines.into_iter().enumerate() {
        let line_number = idx as u32;
        let side = DifftasticSide {
            line_number,
            changes: if line.is_empty() {
                vec![]
            } else {
                vec![DifftasticChange {
                    start: 0,
                    end: line.len() as u32,
                    content: line.to_owned(),
                    highlight: Some("normal".to_owned()),
                }]
            },
        };

        if rhs {
            aligned_lines.push((None, Some(line_number)));
            chunk_lines.push(DifftasticLine {
                lhs: None,
                rhs: Some(side),
            });
        } else {
            aligned_lines.push((Some(line_number), None));
            chunk_lines.push(DifftasticLine {
                lhs: Some(side),
                rhs: None,
            });
        }
    }

    (
        aligned_lines,
        if chunk_lines.is_empty() {
            vec![]
        } else {
            vec![DifftasticChunk { lines: chunk_lines }]
        },
    )
}

fn operation_summaries(
    status: DifftasticStatus,
    fallback: Option<&DifftasticFallback>,
    chunks: &[DifftasticChunk],
    lhs_src: Option<&str>,
    rhs_src: Option<&str>,
) -> Vec<DifftasticOperationSummary> {
    if status == DifftasticStatus::Unchanged {
        return Vec::new();
    }

    let mut operations = chunks
        .iter()
        .filter_map(|chunk| operation_summary_for_chunk(status, fallback, chunk, lhs_src, rhs_src))
        .collect::<Vec<_>>();

    if operations.is_empty() && fallback.is_some() {
        operations.push(DifftasticOperationSummary {
            kind: DifftasticOperationKind::FallbackText,
            lhs_line_range: None,
            rhs_line_range: None,
            changed_line_count: 0,
        });
    }

    operations
}

fn operation_summary_for_chunk(
    status: DifftasticStatus,
    fallback: Option<&DifftasticFallback>,
    chunk: &DifftasticChunk,
    lhs_src: Option<&str>,
    rhs_src: Option<&str>,
) -> Option<DifftasticOperationSummary> {
    let lhs_line_range = line_range_for_chunk(chunk, false);
    let rhs_line_range = line_range_for_chunk(chunk, true);
    let changed_line_count = changed_line_count(chunk);
    if changed_line_count == 0 && lhs_line_range.is_none() && rhs_line_range.is_none() {
        return None;
    }

    let kind = match status {
        DifftasticStatus::Unchanged => return None,
        DifftasticStatus::Created => DifftasticOperationKind::Created,
        DifftasticStatus::Deleted => DifftasticOperationKind::Deleted,
        DifftasticStatus::Changed if fallback.is_some() => DifftasticOperationKind::FallbackText,
        DifftasticStatus::Changed if chunk_is_import_only(chunk, lhs_src, rhs_src) => {
            DifftasticOperationKind::ImportOnly
        }
        DifftasticStatus::Changed if chunk_is_moved_or_reordered(chunk) => {
            DifftasticOperationKind::MovedOrReordered
        }
        DifftasticStatus::Changed => DifftasticOperationKind::Modified,
    };

    Some(DifftasticOperationSummary {
        kind,
        lhs_line_range,
        rhs_line_range,
        changed_line_count,
    })
}

fn line_range_for_chunk(chunk: &DifftasticChunk, rhs: bool) -> Option<DifftasticLineRange> {
    let numbers = chunk
        .lines
        .iter()
        .filter_map(|line| {
            let side = if rhs {
                line.rhs.as_ref()
            } else {
                line.lhs.as_ref()
            }?;
            side_line_is_changed(side).then_some(side.line_number)
        })
        .collect::<Vec<_>>();
    Some(DifftasticLineRange {
        start_line: numbers.iter().min().copied()?,
        end_line: numbers.iter().max().copied()?,
    })
}

fn changed_line_count(chunk: &DifftasticChunk) -> usize {
    let mut lines = BTreeSet::<(&'static str, u32)>::new();
    for line in &chunk.lines {
        if let Some(side) = line.lhs.as_ref().filter(|side| side_line_is_changed(side)) {
            lines.insert(("lhs", side.line_number));
        }
        if let Some(side) = line.rhs.as_ref().filter(|side| side_line_is_changed(side)) {
            lines.insert(("rhs", side.line_number));
        }
    }
    lines.len()
}

fn side_line_is_changed(side: &DifftasticSide) -> bool {
    !side.changes.is_empty()
}

fn chunk_is_import_only(
    chunk: &DifftasticChunk,
    lhs_src: Option<&str>,
    rhs_src: Option<&str>,
) -> bool {
    let lhs_lines = lhs_src.map(source_lines_without_final_terminator);
    let rhs_lines = rhs_src.map(source_lines_without_final_terminator);
    let changed_texts =
        chunk_import_candidate_lines(chunk, lhs_lines.as_deref(), rhs_lines.as_deref());
    !changed_texts.is_empty() && changed_texts.iter().all(|text| is_import_like_line(text))
}

fn is_import_like_line(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("use ")
        || trimmed.starts_with("import ")
        || trimmed.starts_with("export ")
        || trimmed.starts_with("from ")
        || trimmed.starts_with("#include ")
        || trimmed.starts_with("require(")
        || trimmed.starts_with("using ")
}

fn chunk_import_candidate_lines<'a>(
    chunk: &'a DifftasticChunk,
    lhs_lines: Option<&'a [&'a str]>,
    rhs_lines: Option<&'a [&'a str]>,
) -> Vec<&'a str> {
    let mut lines = Vec::new();
    for line in &chunk.lines {
        if let Some(side) = line.lhs.as_ref().filter(|side| side_line_is_changed(side)) {
            lines.push(
                lhs_lines
                    .and_then(|source_lines| source_lines.get(side.line_number as usize).copied())
                    .unwrap_or_else(|| side_first_changed_text(side)),
            );
        }
        if let Some(side) = line.rhs.as_ref().filter(|side| side_line_is_changed(side)) {
            lines.push(
                rhs_lines
                    .and_then(|source_lines| source_lines.get(side.line_number as usize).copied())
                    .unwrap_or_else(|| side_first_changed_text(side)),
            );
        }
    }
    lines
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn side_first_changed_text(side: &DifftasticSide) -> &str {
    side.changes
        .first()
        .map(|change| change.content.as_str())
        .unwrap_or("")
}

fn chunk_is_moved_or_reordered(chunk: &DifftasticChunk) -> bool {
    let shifted_pairs = chunk
        .lines
        .iter()
        .filter_map(|line| Some((line.lhs.as_ref()?, line.rhs.as_ref()?)))
        .filter(|(lhs, rhs)| {
            side_line_is_changed(lhs)
                && side_line_is_changed(rhs)
                && lhs.line_number.abs_diff(rhs.line_number) > 1
        })
        .count();

    if shifted_pairs >= 2 {
        return true;
    }

    let lhs_text = changed_text_fingerprint(chunk, false);
    let rhs_text = changed_text_fingerprint(chunk, true);
    !lhs_text.is_empty()
        && lhs_text == rhs_text
        && line_range_for_chunk(chunk, false) != line_range_for_chunk(chunk, true)
}

fn changed_text_fingerprint(chunk: &DifftasticChunk, rhs: bool) -> Vec<String> {
    let mut text = chunk
        .lines
        .iter()
        .filter_map(|line| {
            if rhs {
                line.rhs.as_ref()
            } else {
                line.lhs.as_ref()
            }
        })
        .filter(|side| side_line_is_changed(side))
        .map(|side| {
            side.changes
                .iter()
                .map(|change| change.content.trim())
                .filter(|content| !content.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|content| !content.is_empty())
        .collect::<Vec<_>>();
    text.sort();
    text
}

fn source_lines_without_final_terminator(src: &str) -> Vec<&str> {
    let mut lines = src.split('\n').collect::<Vec<&str>>();
    if src.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn side_for_line(
    line_num: LineNumber,
    src_lines: &[&str],
    all_matches: &[MatchedPos],
) -> DifftasticSide {
    let mut side = DifftasticSide {
        line_number: line_num.0,
        changes: vec![],
    };

    let Some(src_line) = src_lines.get(line_num.0 as usize) else {
        return side;
    };

    for matched_pos in matches_for_line(all_matches, line_num) {
        side.changes.push(DifftasticChange {
            start: matched_pos.pos.start_col,
            end: matched_pos.pos.end_col,
            content: src_line
                [(matched_pos.pos.start_col as usize)..(matched_pos.pos.end_col as usize)]
                .to_owned(),
            highlight: Some(highlight_name(&matched_pos.kind).to_owned()),
        });
    }

    side
}

fn matches_for_line(
    matches: &[MatchedPos],
    line_num: LineNumber,
) -> impl Iterator<Item = &MatchedPos> {
    matches
        .iter()
        .filter(move |matched_pos| matched_pos.pos.line == line_num)
        .filter(|matched_pos| matched_pos.kind.is_novel())
}

fn highlight_name(kind: &MatchKind) -> &'static str {
    let highlight = match kind {
        MatchKind::Ignored { highlight, .. } => highlight,
        MatchKind::UnchangedToken { highlight, .. } => highlight,
        MatchKind::Novel { highlight, .. } => highlight,
        MatchKind::NovelWord { highlight, .. } => highlight,
        MatchKind::UnchangedPartOfNovelItem { highlight, .. } => highlight,
    };

    match highlight {
        TokenKind::Delimiter => "delimiter",
        TokenKind::Atom(atom) => match atom {
            AtomKind::String(StringKind::StringLiteral) => "string",
            AtomKind::String(StringKind::Text) => "normal",
            AtomKind::Keyword => "keyword",
            AtomKind::Comment => "comment",
            AtomKind::Type => "type",
            AtomKind::Normal => "normal",
            AtomKind::CanIgnore => "normal",
            AtomKind::TreeSitterError => "tree_sitter_error",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> DifftasticOptions {
        DifftasticOptions {
            context_lines: 0,
            ..DifftasticOptions::default()
        }
    }

    #[test]
    fn simple_changed_file() {
        let diff = diff_texts(
            "src/lib.rs",
            "fn value() -> i32 {\n    1\n}\n",
            "src/lib.rs",
            "fn value() -> i32 {\n    2\n}\n",
            &options(),
        )
        .unwrap();

        assert_eq!(diff.status, DifftasticStatus::Changed);
        assert_eq!(diff.language.as_deref(), Some("Rust"));
        assert!(diff.fallback.is_none());
        assert!(diff
            .operations
            .iter()
            .any(|operation| operation.kind == DifftasticOperationKind::Modified));
        assert!(diff
            .chunks
            .iter()
            .flat_map(|chunk| &chunk.lines)
            .any(
                |line| line.rhs.as_ref().is_some_and(|side| side.line_number == 1
                    && side.changes.iter().any(|change| change.content == "2"))
            ));
    }

    #[test]
    fn created_file() {
        let diff = diff_texts(
            "/dev/null",
            "",
            "src/lib.rs",
            "pub fn value() -> i32 {\n    1\n}\n",
            &options(),
        )
        .unwrap();

        assert_eq!(diff.status, DifftasticStatus::Created);
        assert_eq!(diff.previous_path, None);
        assert!(diff
            .operations
            .iter()
            .all(|operation| operation.kind == DifftasticOperationKind::Created));
        assert!(diff
            .chunks
            .iter()
            .flat_map(|chunk| &chunk.lines)
            .all(|line| line.lhs.is_none() && line.rhs.is_some()));
    }

    #[test]
    fn deleted_file() {
        let diff = diff_texts(
            "src/lib.rs",
            "pub fn value() -> i32 {\n    1\n}\n",
            "/dev/null",
            "",
            &options(),
        )
        .unwrap();

        assert_eq!(diff.status, DifftasticStatus::Deleted);
        assert_eq!(diff.path, "src/lib.rs");
        assert!(diff
            .operations
            .iter()
            .all(|operation| operation.kind == DifftasticOperationKind::Deleted));
        assert!(diff
            .chunks
            .iter()
            .flat_map(|chunk| &chunk.lines)
            .all(|line| line.lhs.is_some() && line.rhs.is_none()));
    }

    #[test]
    fn unchanged_file() {
        let diff = diff_texts(
            "src/lib.rs",
            "pub fn value() -> i32 {\n    1\n}\n",
            "src/lib.rs",
            "pub fn value() -> i32 {\n    1\n}\n",
            &options(),
        )
        .unwrap();

        assert_eq!(diff.status, DifftasticStatus::Unchanged);
        assert_eq!(diff.language.as_deref(), Some("Rust"));
        assert!(diff.chunks.is_empty());
        assert!(diff.aligned_lines.is_empty());
        assert!(diff.operations.is_empty());
    }

    #[test]
    fn one_sided_chunk_lines() {
        let diff = diff_texts(
            "src/lib.rs",
            "fn main() {\n    println!(\"a\");\n}\n",
            "src/lib.rs",
            "fn main() {\n    println!(\"a\");\n    println!(\"b\");\n}\n",
            &options(),
        )
        .unwrap();

        assert_eq!(diff.status, DifftasticStatus::Changed);
        assert!(diff
            .chunks
            .iter()
            .flat_map(|chunk| &chunk.lines)
            .any(|line| line.lhs.is_none() && line.rhs.is_some()));
    }

    #[test]
    fn unsupported_language_hint_falls_back_to_text() {
        let mut opts = options();
        opts.language_hint = Some("Definitely Not A Language".to_owned());

        let diff = diff_texts(
            "src/lib.rs",
            "fn value() -> i32 {\n    1\n}\n",
            "src/lib.rs",
            "fn value() -> i32 {\n    2\n}\n",
            &opts,
        )
        .unwrap();

        assert_eq!(diff.language, None);
        assert_eq!(
            diff.fallback
                .as_ref()
                .map(|fallback| fallback.reason.as_str()),
            Some("unsupported language hint: Definitely Not A Language")
        );
        assert_eq!(diff.status, DifftasticStatus::Changed);
    }

    #[test]
    fn import_only_change_is_classified() {
        let diff = diff_texts(
            "src/lib.rs",
            "use std::fmt;\n\nfn value() -> i32 {\n    1\n}\n",
            "src/lib.rs",
            "use std::cmp;\nuse std::fmt;\n\nfn value() -> i32 {\n    1\n}\n",
            &options(),
        )
        .unwrap();

        assert!(diff
            .operations
            .iter()
            .any(|operation| operation.kind == DifftasticOperationKind::ImportOnly));
    }

    #[test]
    fn fallback_operation_is_reported_for_unsupported_text() {
        let mut opts = options();
        opts.language_hint = Some("Definitely Not A Language".to_owned());

        let diff = diff_texts("a.unknown", "alpha\n", "a.unknown", "beta\n", &opts).unwrap();

        assert!(diff
            .operations
            .iter()
            .any(|operation| operation.kind == DifftasticOperationKind::FallbackText));
    }
}
