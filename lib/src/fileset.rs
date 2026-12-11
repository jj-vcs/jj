// Copyright 2024 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Functional language for selecting a set of paths.

use std::collections::HashMap;
use std::path;
use std::sync::LazyLock;

use itertools::Itertools as _;
pub use jj_core::fileset_backend::FilePattern;
pub use jj_core::fileset_backend::FilesetExpression;
use jj_core::matchers::PathGlobPattern;
use jj_core::repo_path::RelativePathParseError;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::symbol_util::format_string;
use jj_dsl::dsl_util::collect_similar;
use thiserror::Error;

use crate::fileset_parser;
use crate::fileset_parser::BinaryOp;
use crate::fileset_parser::ExpressionKind;
use crate::fileset_parser::ExpressionNode;
pub use crate::fileset_parser::FilesetAliasesMap;
pub use crate::fileset_parser::FilesetDiagnostics;
pub use crate::fileset_parser::FilesetParseError;
pub use crate::fileset_parser::FilesetParseErrorKind;
pub use crate::fileset_parser::FilesetParseResult;
use crate::fileset_parser::FunctionCallNode;
use crate::fileset_parser::UnaryOp;
use crate::ui_path::RepoPathUiConverter;
use crate::ui_path::UiPathParseError;
use crate::working_copy::WorkingCopy;

/// Error occurred during file pattern parsing.
#[derive(Debug, Error)]
pub enum FilePatternParseError {
    /// Unknown pattern kind is specified.
    #[error("Invalid file pattern kind `{0}:`")]
    InvalidKind(String),
    /// Failed to parse input UI path.
    #[error(transparent)]
    UiPath(#[from] UiPathParseError),
    /// Failed to parse input workspace-relative path.
    #[error(transparent)]
    RelativePath(#[from] RelativePathParseError),
    /// Failed to parse glob pattern.
    #[error(transparent)]
    GlobPattern(#[from] globset::Error),
}

/// Parses the given `input` string as pattern of the specified `kind`.
fn parse_pattern_kind(
    path_converter: &RepoPathUiConverter,
    input: &str,
    kind: &str,
) -> Result<FilePattern, FilePatternParseError> {
    // Naming convention:
    // * path normalization
    //   * cwd: cwd-relative path (default)
    //   * root: workspace-relative path
    // * where to anchor
    //   * file: exact file path
    //   * prefix: path prefix (files under directory recursively)
    //   * files-in: files in directory non-recursively
    //   * name: file name component (or suffix match?)
    //   * substring: substring match?
    // * string pattern syntax (+ case sensitivity?)
    //   * path: literal path (default) (default anchor: prefix)
    //   * glob: glob pattern (default anchor: file)
    //   * regex?
    match kind {
        "cwd" => parse_cwd_prefix_path(path_converter, input),
        "cwd-file" | "file" => parse_cwd_file_path(path_converter, input),
        "cwd-glob" | "glob" => parse_cwd_file_glob(path_converter, input),
        "cwd-glob-i" | "glob-i" => parse_cwd_file_glob_i(path_converter, input),
        "cwd-prefix-glob" | "prefix-glob" => parse_cwd_prefix_glob(path_converter, input),
        "cwd-prefix-glob-i" | "prefix-glob-i" => parse_cwd_prefix_glob_i(path_converter, input),
        "root" => parse_root_prefix_path(input),
        "root-file" => parse_root_file_path(input),
        "root-glob" => parse_root_file_glob(input),
        "root-glob-i" => parse_root_file_glob_i(input),
        "root-prefix-glob" => parse_root_prefix_glob(input),
        "root-prefix-glob-i" => parse_root_prefix_glob_i(input),
        _ => Err(FilePatternParseError::InvalidKind(kind.to_owned())),
    }
}

/// Parses pattern that matches cwd-relative file (or exact) path.
fn parse_cwd_file_path(
    path_converter: &RepoPathUiConverter,
    input: impl AsRef<str>,
) -> Result<FilePattern, FilePatternParseError> {
    let path = path_converter.parse_file_path(input.as_ref())?;
    Ok(FilePattern::FilePath(path))
}

/// Parses pattern that matches cwd-relative path prefix.
fn parse_cwd_prefix_path(
    path_converter: &RepoPathUiConverter,
    input: impl AsRef<str>,
) -> Result<FilePattern, FilePatternParseError> {
    let path = path_converter.parse_file_path(input.as_ref())?;
    Ok(FilePattern::PrefixPath(path))
}

/// Parses pattern that matches cwd-relative file path glob.
fn parse_cwd_file_glob(
    path_converter: &RepoPathUiConverter,
    input: impl AsRef<str>,
) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path(input.as_ref());
    let dir = path_converter.parse_file_path(dir)?;
    file_glob_at(dir, pattern, false)
}

/// Parses pattern that matches cwd-relative file path glob
/// (case-insensitive).
fn parse_cwd_file_glob_i(
    path_converter: &RepoPathUiConverter,
    input: impl AsRef<str>,
) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path_i(input.as_ref());
    let dir = path_converter.parse_file_path(dir)?;
    file_glob_at(dir, pattern, true)
}

/// Parses pattern that matches cwd-relative path prefix by glob.
fn parse_cwd_prefix_glob(
    path_converter: &RepoPathUiConverter,
    input: impl AsRef<str>,
) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path(input.as_ref());
    let dir = path_converter.parse_file_path(dir)?;
    prefix_glob_at(dir, pattern, false)
}

/// Parses pattern that matches cwd-relative path prefix by glob
/// (case-insensitive).
fn parse_cwd_prefix_glob_i(
    path_converter: &RepoPathUiConverter,
    input: impl AsRef<str>,
) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path_i(input.as_ref());
    let dir = path_converter.parse_file_path(dir)?;
    prefix_glob_at(dir, pattern, true)
}

/// Parses pattern that matches workspace-relative file (or exact) path.
fn parse_root_file_path(input: impl AsRef<str>) -> Result<FilePattern, FilePatternParseError> {
    // TODO: Let caller pass in converter for root-relative paths too
    let path = RepoPathBuf::from_relative_path(input.as_ref())?;
    Ok(FilePattern::FilePath(path))
}

/// Parses pattern that matches workspace-relative path prefix.
fn parse_root_prefix_path(input: impl AsRef<str>) -> Result<FilePattern, FilePatternParseError> {
    let path = RepoPathBuf::from_relative_path(input.as_ref())?;
    Ok(FilePattern::PrefixPath(path))
}

/// Parses pattern that matches workspace-relative file path glob.
fn parse_root_file_glob(input: impl AsRef<str>) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path(input.as_ref());
    let dir = RepoPathBuf::from_relative_path(dir)?;
    file_glob_at(dir, pattern, false)
}

/// Parses pattern that matches workspace-relative file path glob
/// (case-insensitive).
fn parse_root_file_glob_i(input: impl AsRef<str>) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path_i(input.as_ref());
    let dir = RepoPathBuf::from_relative_path(dir)?;
    file_glob_at(dir, pattern, true)
}

/// Parses pattern that matches workspace-relative path prefix by glob.
fn parse_root_prefix_glob(input: impl AsRef<str>) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path(input.as_ref());
    let dir = RepoPathBuf::from_relative_path(dir)?;
    prefix_glob_at(dir, pattern, false)
}

/// Parses pattern that matches workspace-relative path prefix by glob
/// (case-insensitive).
fn parse_root_prefix_glob_i(input: impl AsRef<str>) -> Result<FilePattern, FilePatternParseError> {
    let (dir, pattern) = split_glob_path_i(input.as_ref());
    let dir = RepoPathBuf::from_relative_path(dir)?;
    prefix_glob_at(dir, pattern, true)
}

fn file_glob_at(
    dir: RepoPathBuf,
    input: &str,
    icase: bool,
) -> Result<FilePattern, FilePatternParseError> {
    if input.is_empty() {
        return Ok(FilePattern::FilePath(dir));
    }
    // Normalize separator to '/', reject ".." which will never match
    let normalized = RepoPathBuf::from_relative_path(input)?;
    let pattern = Box::new(parse_file_glob(
        normalized.as_internal_file_string(),
        icase,
    )?);
    Ok(FilePattern::FileGlob { dir, pattern })
}

fn prefix_glob_at(
    dir: RepoPathBuf,
    input: &str,
    icase: bool,
) -> Result<FilePattern, FilePatternParseError> {
    if input.is_empty() {
        return Ok(FilePattern::PrefixPath(dir));
    }
    // Normalize separator to '/', reject ".." which will never match
    let normalized = RepoPathBuf::from_relative_path(input)?;
    let pattern = Box::new(parse_file_glob(
        normalized.as_internal_file_string(),
        icase,
    )?);
    Ok(FilePattern::PrefixGlob { dir, pattern })
}

fn parse_file_glob(input: &str, icase: bool) -> Result<PathGlobPattern, globset::Error> {
    if icase {
        PathGlobPattern::parse_i(input)
    } else {
        PathGlobPattern::parse(input)
    }
}

/// Checks if a character is a glob metacharacter.
fn is_glob_char(c: char) -> bool {
    // See globset::escape(). In addition to that, backslash is parsed as an
    // escape sequence on Unix.
    const GLOB_CHARS: &[char] = if cfg!(windows) {
        &['?', '*', '[', ']', '{', '}']
    } else {
        &['?', '*', '[', ']', '{', '}', '\\']
    };
    GLOB_CHARS.contains(&c)
}

/// Splits `input` path into literal directory path and glob pattern.
fn split_glob_path(input: &str) -> (&str, &str) {
    let prefix_len = input
        .split_inclusive(path::is_separator)
        .take_while(|component| !component.contains(is_glob_char))
        .map(|component| component.len())
        .sum();
    input.split_at(prefix_len)
}

/// Splits `input` path into literal directory path and glob pattern, for
/// case-insensitive patterns.
fn split_glob_path_i(input: &str) -> (&str, &str) {
    let prefix_len = input
        .split_inclusive(path::is_separator)
        .take_while(|component| {
            !component.contains(|c: char| c.is_ascii_alphabetic() || is_glob_char(c))
        })
        .map(|component| component.len())
        .sum();
    input.split_at(prefix_len)
}

type FilesetFunction = fn(
    &mut FilesetDiagnostics,
    &FilesetParseContext,
    &FunctionCallNode,
) -> FilesetParseResult<FilesetExpression>;

static BUILTIN_FUNCTION_MAP: LazyLock<HashMap<&str, FilesetFunction>> = LazyLock::new(|| {
    // Not using maplit::hashmap!{} or custom declarative macro here because
    // code completion inside macro is quite restricted.
    let mut map: HashMap<&str, FilesetFunction> = HashMap::new();
    map.insert("none", |_diagnostics, _context, function| {
        function.expect_no_arguments()?;
        Ok(FilesetExpression::none())
    });
    map.insert("all", |_diagnostics, _context, function| {
        function.expect_no_arguments()?;
        Ok(FilesetExpression::all())
    });
    map.insert("sparse", |_diagnostics, context, function| {
        function.expect_no_arguments()?;
        let working_copy = context.working_copy.ok_or_else(|| {
            FilesetParseError::expression(
                "`sparse()` is not available in this context",
                function.name_span,
            )
        })?;
        let sparse_patterns = working_copy.sparse_patterns().map_err(|err| {
            FilesetParseError::expression("Failed to read sparse patterns", function.name_span)
                .with_source(err)
        })?;
        Ok(sparse_patterns.clone())
    });
    map
});

fn resolve_function(
    diagnostics: &mut FilesetDiagnostics,
    context: &FilesetParseContext,
    function: &FunctionCallNode,
) -> FilesetParseResult<FilesetExpression> {
    if let Some(func) = BUILTIN_FUNCTION_MAP.get(function.name) {
        func(diagnostics, context, function)
    } else {
        Err(FilesetParseError::new(
            FilesetParseErrorKind::NoSuchFunction {
                name: function.name.to_owned(),
                candidates: collect_similar(function.name, BUILTIN_FUNCTION_MAP.keys()),
            },
            function.name_span,
        ))
    }
}

fn resolve_expression(
    diagnostics: &mut FilesetDiagnostics,
    context: &FilesetParseContext,
    node: &ExpressionNode,
) -> FilesetParseResult<FilesetExpression> {
    let path_converter = context.path_converter;
    fileset_parser::catch_aliases(diagnostics, node, |diagnostics, node| {
        let wrap_pattern_error =
            |err| FilesetParseError::expression("Invalid file pattern", node.span).with_source(err);
        match &node.kind {
            ExpressionKind::Identifier(name) => {
                let pattern =
                    parse_cwd_prefix_glob(path_converter, name).map_err(wrap_pattern_error)?;
                Ok(FilesetExpression::pattern(pattern))
            }
            ExpressionKind::String(name) => {
                let pattern =
                    parse_cwd_prefix_glob(path_converter, name).map_err(wrap_pattern_error)?;
                Ok(FilesetExpression::pattern(pattern))
            }
            ExpressionKind::Pattern(pattern) => {
                let value = fileset_parser::expect_string_literal("string", &pattern.value)?;
                let pattern = parse_pattern_kind(path_converter, value, pattern.name)
                    .map_err(wrap_pattern_error)?;
                Ok(FilesetExpression::pattern(pattern))
            }
            ExpressionKind::Unary(op, arg_node) => {
                let arg = resolve_expression(diagnostics, context, arg_node)?;
                match op {
                    UnaryOp::Negate => Ok(FilesetExpression::all().difference(arg)),
                }
            }
            ExpressionKind::Binary(op, lhs_node, rhs_node) => {
                let lhs = resolve_expression(diagnostics, context, lhs_node)?;
                let rhs = resolve_expression(diagnostics, context, rhs_node)?;
                match op {
                    BinaryOp::Intersection => Ok(lhs.intersection(rhs)),
                    BinaryOp::Difference => Ok(lhs.difference(rhs)),
                }
            }
            ExpressionKind::UnionAll(nodes) => {
                let expressions = nodes
                    .iter()
                    .map(|node| resolve_expression(diagnostics, context, node))
                    .try_collect()?;
                Ok(FilesetExpression::union_all(expressions))
            }
            ExpressionKind::FunctionCall(function) => {
                resolve_function(diagnostics, context, function)
            }
            ExpressionKind::AliasExpanded(..) => unreachable!(),
        }
    })
}

/// Information needed to parse fileset expression.
#[derive(Clone)]
pub struct FilesetParseContext<'a> {
    /// Aliases to be expanded.
    pub aliases_map: &'a FilesetAliasesMap,
    /// Context to resolve cwd-relative paths.
    pub path_converter: &'a RepoPathUiConverter,
    /// Working copy whose sparse patterns `sparse()` resolves to.
    pub working_copy: Option<&'a dyn WorkingCopy>,
}

/// Parses text into `FilesetExpression` without bare string fallback.
pub fn parse(
    diagnostics: &mut FilesetDiagnostics,
    text: &str,
    context: &FilesetParseContext,
) -> FilesetParseResult<FilesetExpression> {
    let node = fileset_parser::parse_program(text)?;
    let node = fileset_parser::expand_aliases(node, context.aliases_map)?;
    // TODO: add basic tree substitution pass to eliminate redundant expressions
    resolve_expression(diagnostics, context, &node)
}

/// Parses text into `FilesetExpression` with bare string fallback.
///
/// If the text can't be parsed as a fileset expression, and if it doesn't
/// contain any operator-like characters, it will be parsed as a file path.
pub fn parse_maybe_bare(
    diagnostics: &mut FilesetDiagnostics,
    text: &str,
    context: &FilesetParseContext,
) -> FilesetParseResult<FilesetExpression> {
    let node = fileset_parser::parse_program_or_bare_string(text)?;
    let node = fileset_parser::expand_aliases(node, context.aliases_map)?;
    // TODO: add basic tree substitution pass to eliminate redundant expressions
    resolve_expression(diagnostics, context, &node)
}

/// Formats the expression as fileset text.
///
/// Paths are formatted relative to the workspace root, so the text should be
/// parsed with the current directory set to the workspace root. Like the
/// paths typed by users, they're formatted as bare identifiers if possible,
/// which may be substituted by user aliases when parsed.
pub fn format_workspace_relative(expression: &FilesetExpression) -> String {
    let mut text = String::new();
    format_expression(&mut text, expression, Precedence::Union);
    text
}

/// How tightly an operand must bind in order to be formatted without
/// parentheses.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Precedence {
    Union,
    Intersection,
    Primary,
}

fn format_expression(text: &mut String, expression: &FilesetExpression, min: Precedence) {
    let precedence = match expression {
        FilesetExpression::UnionAll(expressions) if !expressions.is_empty() => Precedence::Union,
        FilesetExpression::Intersection(..) => Precedence::Intersection,
        FilesetExpression::Pattern(pattern) if case_sensitive_glob_dir(pattern).is_some() => {
            Precedence::Intersection
        }
        FilesetExpression::Difference(lhs, _) if **lhs != FilesetExpression::All => {
            Precedence::Intersection
        }
        _ => Precedence::Primary,
    };
    let needs_parens = precedence < min;
    if needs_parens {
        text.push('(');
    }
    match expression {
        FilesetExpression::None => text.push_str("none()"),
        FilesetExpression::All => text.push_str("all()"),
        FilesetExpression::Pattern(pattern) => {
            if let Some(dir) = case_sensitive_glob_dir(pattern) {
                format_pattern(text, &FilePattern::PrefixPath(dir.to_owned()));
                text.push_str(" & ");
            }
            format_pattern(text, pattern);
        }
        FilesetExpression::UnionAll(expressions) if expressions.is_empty() => {
            text.push_str("none()");
        }
        FilesetExpression::UnionAll(expressions) => {
            for (i, expression) in expressions.iter().enumerate() {
                if i > 0 {
                    text.push_str(" | ");
                }
                format_expression(text, expression, Precedence::Union);
            }
        }
        FilesetExpression::Intersection(lhs, rhs) => {
            format_expression(text, lhs, Precedence::Intersection);
            text.push_str(" & ");
            format_expression(text, rhs, Precedence::Primary);
        }
        FilesetExpression::Difference(lhs, rhs) if **lhs == FilesetExpression::All => {
            text.push('~');
            format_expression(text, rhs, Precedence::Primary);
        }
        FilesetExpression::Difference(lhs, rhs) => {
            format_expression(text, lhs, Precedence::Intersection);
            text.push_str(" ~ ");
            format_expression(text, rhs, Precedence::Primary);
        }
    }
    if needs_parens {
        text.push(')');
    }
}

fn format_pattern(text: &mut String, pattern: &FilePattern) {
    let (kind, value) = match pattern {
        FilePattern::FilePath(path) => ("file:", path_to_text(path)),
        FilePattern::PrefixPath(path) => {
            // Bare strings with glob characters are parsed as globs
            let path = path_to_text(path);
            let kind = if path.contains(is_glob_char) {
                "cwd:"
            } else {
                ""
            };
            (kind, path)
        }
        FilePattern::FileGlob { dir, pattern } => {
            let kind = if pattern.is_case_insensitive() {
                "glob-i:"
            } else {
                "glob:"
            };
            (kind, glob_to_text(dir, pattern))
        }
        FilePattern::PrefixGlob { dir, pattern } => {
            let kind = if pattern.is_case_insensitive() {
                "prefix-glob-i:"
            } else {
                "prefix-glob:"
            };
            (kind, glob_to_text(dir, pattern))
        }
    };
    text.push_str(kind);
    if fileset_parser::is_identifier(&value) {
        text.push_str(&value);
    } else {
        text.push_str(&format_string(&value));
    }
}

/// Returns the directory of a case-insensitive glob if it would be matched
/// case-insensitively when the glob is parsed back.
///
/// The directory is always matched case-sensitively, but only the leading
/// path components without letters are parsed as the directory.
fn case_sensitive_glob_dir(pattern: &FilePattern) -> Option<&RepoPath> {
    match pattern {
        FilePattern::FileGlob { dir, pattern } | FilePattern::PrefixGlob { dir, pattern }
            if pattern.is_case_insensitive()
                && dir
                    .as_internal_file_string()
                    .contains(|c: char| c.is_ascii_alphabetic()) =>
        {
            Some(dir)
        }
        _ => None,
    }
}

fn path_to_text(path: &RepoPath) -> String {
    if path.is_root() {
        ".".to_owned()
    } else {
        path.as_internal_file_string().to_owned()
    }
}

fn glob_to_text(dir: &RepoPath, pattern: &PathGlobPattern) -> String {
    if dir.is_root() {
        return pattern.as_str().to_owned();
    }
    let dir = dir.as_internal_file_string();
    // Backslash is an escape character in globs on Unix
    let dir = if cfg!(windows) {
        globset::escape(dir)
    } else {
        globset::escape(&dir.replace('\\', r"\\"))
    };
    format!("{dir}/{}", pattern.as_str())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::tests::TestResult;

    fn insta_settings() -> insta::Settings {
        let mut settings = insta::Settings::clone_current();
        // Collapse short "Thing(_,)" repeatedly to save vertical space and make
        // the output more readable.
        for _ in 0..4 {
            settings.add_filter(
                r"(?x)
                \b([A-Z]\w*)\(\n
                    \s*(.{1,60}),\n
                \s*\)",
                "$1($2)",
            );
        }
        settings
    }

    #[test]
    fn test_parse_file_pattern() -> TestResult {
        let settings = insta_settings();
        let _guard = settings.bind_to_scope();
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/ws/cur"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text| parse_maybe_bare(&mut FilesetDiagnostics::new(), text, &context);

        // cwd-relative patterns
        insta::assert_debug_snapshot!(
            parse(".")?,
            @r#"Pattern(PrefixPath("cur"))"#);
        insta::assert_debug_snapshot!(
            parse("..")?,
            @r#"Pattern(PrefixPath(""))"#);
        assert!(parse("../..").is_err());
        insta::assert_debug_snapshot!(
            parse("foo")?,
            @r#"Pattern(PrefixPath("cur/foo"))"#);
        insta::assert_debug_snapshot!(
            parse("*.*")?,
            @r#"
        Pattern(
            PrefixGlob {
                dir: "cur",
                pattern: PathGlobPattern {
                    glob: "*.*",
                    re: "(?-u)^[^/]*\\.[^/]*$",
                    ..
                },
            },
        )
        "#);
        insta::assert_debug_snapshot!(
            parse("cwd:.")?,
            @r#"Pattern(PrefixPath("cur"))"#);
        insta::assert_debug_snapshot!(
            parse("cwd-file:foo")?,
            @r#"Pattern(FilePath("cur/foo"))"#);
        insta::assert_debug_snapshot!(
            parse("file:../foo/bar")?,
            @r#"Pattern(FilePath("foo/bar"))"#);

        // workspace-relative patterns
        insta::assert_debug_snapshot!(
            parse("root:.")?,
            @r#"Pattern(PrefixPath(""))"#);
        assert!(parse("root:..").is_err());
        insta::assert_debug_snapshot!(
            parse("root:foo/bar")?,
            @r#"Pattern(PrefixPath("foo/bar"))"#);
        insta::assert_debug_snapshot!(
            parse("root-file:bar")?,
            @r#"Pattern(FilePath("bar"))"#);

        insta::assert_debug_snapshot!(
            parse("file:(foo|bar)").unwrap_err().kind(),
            @r#"Expression("Expected string")"#);
        Ok(())
    }

    #[test]
    fn test_parse_glob_pattern() -> TestResult {
        let settings = insta_settings();
        let _guard = settings.bind_to_scope();
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                // meta character in cwd path shouldn't be expanded
                cwd: PathBuf::from("/ws/cur*"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text| parse_maybe_bare(&mut FilesetDiagnostics::new(), text, &context);

        // cwd-relative, without meta characters
        insta::assert_debug_snapshot!(
            parse(r#"cwd-glob:"foo""#)?,
            @r#"Pattern(FilePath("cur*/foo"))"#);
        // Strictly speaking, glob:"" shouldn't match a file named <cwd>, but
        // file pattern doesn't distinguish "foo/" from "foo".
        insta::assert_debug_snapshot!(
            parse(r#"glob:"""#)?,
            @r#"Pattern(FilePath("cur*"))"#);
        insta::assert_debug_snapshot!(
            parse(r#"glob:".""#)?,
            @r#"Pattern(FilePath("cur*"))"#);
        insta::assert_debug_snapshot!(
            parse(r#"glob:"..""#)?,
            @r#"Pattern(FilePath(""))"#);

        // cwd-relative, with meta characters
        insta::assert_debug_snapshot!(
            parse(r#"glob:"*""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur*",
                pattern: PathGlobPattern {
                    glob: "*",
                    re: "(?-u)^[^/]*$",
                    ..
                },
            },
        )
        "#);
        insta::assert_debug_snapshot!(
            parse(r#"glob:"./*""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur*",
                pattern: PathGlobPattern {
                    glob: "*",
                    re: "(?-u)^[^/]*$",
                    ..
                },
            },
        )
        "#);
        insta::assert_debug_snapshot!(
            parse(r#"glob:"../*""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "",
                pattern: PathGlobPattern {
                    glob: "*",
                    re: "(?-u)^[^/]*$",
                    ..
                },
            },
        )
        "#);
        // glob:"**" is equivalent to root-glob:"<cwd>/**", not root-glob:"**"
        insta::assert_debug_snapshot!(
            parse(r#"glob:"**""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur*",
                pattern: PathGlobPattern {
                    glob: "**",
                    re: "(?-u)^.*$",
                    ..
                },
            },
        )
        "#);
        insta::assert_debug_snapshot!(
            parse(r#"glob:"../foo/b?r/baz""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "foo",
                pattern: PathGlobPattern {
                    glob: "b?r/baz",
                    re: "(?-u)^b[^/]r/baz$",
                    ..
                },
            },
        )
        "#);
        assert!(parse(r#"glob:"../../*""#).is_err());
        assert!(parse(r#"glob-i:"../../*""#).is_err());
        assert!(parse(r#"glob:"/*""#).is_err());
        assert!(parse(r#"glob-i:"/*""#).is_err());
        // no support for relative path component after glob meta character
        assert!(parse(r#"glob:"*/..""#).is_err());
        assert!(parse(r#"glob-i:"*/..""#).is_err());

        if cfg!(windows) {
            // cwd-relative, with Windows path separators
            insta::assert_debug_snapshot!(
                parse(r#"glob:"..\\foo\\*\\bar""#)?, @r#"
            Pattern(
                FileGlob {
                    dir: "foo",
                    pattern: PathGlobPattern {
                        glob: "*/bar",
                        re: "(?-u)^[^/]*/bar$",
                        ..
                    },
                },
            )
            "#);
        } else {
            // backslash is an escape character on Unix
            insta::assert_debug_snapshot!(
                parse(r#"glob:"..\\foo\\*\\bar""#)?, @r#"
            Pattern(
                FileGlob {
                    dir: "cur*",
                    pattern: PathGlobPattern {
                        glob: "..\\foo\\*\\bar",
                        re: "(?-u)^\\.\\.foo\\*bar$",
                        ..
                    },
                },
            )
            "#);
        }

        // workspace-relative, without meta characters
        insta::assert_debug_snapshot!(
            parse(r#"root-glob:"foo""#)?,
            @r#"Pattern(FilePath("foo"))"#);
        insta::assert_debug_snapshot!(
            parse(r#"root-glob:"""#)?,
            @r#"Pattern(FilePath(""))"#);
        insta::assert_debug_snapshot!(
            parse(r#"root-glob:".""#)?,
            @r#"Pattern(FilePath(""))"#);

        // workspace-relative, with meta characters
        insta::assert_debug_snapshot!(
            parse(r#"root-glob:"*""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "",
                pattern: PathGlobPattern {
                    glob: "*",
                    re: "(?-u)^[^/]*$",
                    ..
                },
            },
        )
        "#);
        insta::assert_debug_snapshot!(
            parse(r#"root-glob:"foo/bar/b[az]""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "foo/bar",
                pattern: PathGlobPattern {
                    glob: "b[az]",
                    re: "(?-u)^b[az]$",
                    ..
                },
            },
        )
        "#);
        insta::assert_debug_snapshot!(
            parse(r#"root-glob:"foo/bar/b{ar,az}""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "foo/bar",
                pattern: PathGlobPattern {
                    glob: "b{ar,az}",
                    re: "(?-u)^b(?:ar|az)$",
                    ..
                },
            },
        )
        "#);
        assert!(parse(r#"root-glob:"../*""#).is_err());
        assert!(parse(r#"root-glob-i:"../*""#).is_err());
        assert!(parse(r#"root-glob:"/*""#).is_err());
        assert!(parse(r#"root-glob-i:"/*""#).is_err());

        // workspace-relative, backslash escape without meta characters
        if cfg!(not(windows)) {
            insta::assert_debug_snapshot!(
                parse(r#"root-glob:'foo/bar\baz'"#)?, @r#"
            Pattern(
                FileGlob {
                    dir: "foo",
                    pattern: PathGlobPattern {
                        glob: "bar\\baz",
                        re: "(?-u)^barbaz$",
                        ..
                    },
                },
            )
            "#);
        }
        Ok(())
    }

    #[test]
    fn test_parse_glob_pattern_case_insensitive() -> TestResult {
        let settings = insta_settings();
        let _guard = settings.bind_to_scope();
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/ws/cur"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text| parse_maybe_bare(&mut FilesetDiagnostics::new(), text, &context);

        // cwd-relative case-insensitive glob
        insta::assert_debug_snapshot!(
            parse(r#"glob-i:"*.TXT""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur",
                pattern: PathGlobPattern {
                    glob: "*.TXT",
                    re: "(?-u)(?i)^[^/]*\\.TXT$",
                    ..
                },
            },
        )
        "#);

        // cwd-relative case-insensitive glob with more specific pattern
        insta::assert_debug_snapshot!(
            parse(r#"cwd-glob-i:"[Ff]oo""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur",
                pattern: PathGlobPattern {
                    glob: "[Ff]oo",
                    re: "(?-u)(?i)^[Ff]oo$",
                    ..
                },
            },
        )
        "#);

        // workspace-relative case-insensitive glob
        insta::assert_debug_snapshot!(
            parse(r#"root-glob-i:"*.Rs""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "",
                pattern: PathGlobPattern {
                    glob: "*.Rs",
                    re: "(?-u)(?i)^[^/]*\\.Rs$",
                    ..
                },
            },
        )
        "#);

        // case-insensitive pattern with directory component (should not split the path)
        insta::assert_debug_snapshot!(
            parse(r#"glob-i:"SubDir/*.rs""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur",
                pattern: PathGlobPattern {
                    glob: "SubDir/*.rs",
                    re: "(?-u)(?i)^SubDir/[^/]*\\.rs$",
                    ..
                },
            },
        )
        "#);

        // case-sensitive pattern with directory component (should split the path)
        insta::assert_debug_snapshot!(
            parse(r#"glob:"SubDir/*.rs""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur/SubDir",
                pattern: PathGlobPattern {
                    glob: "*.rs",
                    re: "(?-u)^[^/]*\\.rs$",
                    ..
                },
            },
        )
        "#);

        // case-insensitive pattern with leading dots (should split dots but not dirs)
        insta::assert_debug_snapshot!(
            parse(r#"glob-i:"../SomeDir/*.rs""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "",
                pattern: PathGlobPattern {
                    glob: "SomeDir/*.rs",
                    re: "(?-u)(?i)^SomeDir/[^/]*\\.rs$",
                    ..
                },
            },
        )
        "#);

        // case-insensitive pattern with single leading dot
        insta::assert_debug_snapshot!(
            parse(r#"glob-i:"./SomeFile*.txt""#)?, @r#"
        Pattern(
            FileGlob {
                dir: "cur",
                pattern: PathGlobPattern {
                    glob: "SomeFile*.txt",
                    re: "(?-u)(?i)^SomeFile[^/]*\\.txt$",
                    ..
                },
            },
        )
        "#);
        Ok(())
    }

    #[test]
    fn test_parse_prefix_glob_pattern() -> TestResult {
        let settings = insta_settings();
        let _guard = settings.bind_to_scope();
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                // meta character in cwd path shouldn't be expanded
                cwd: PathBuf::from("/ws/cur*"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text| parse_maybe_bare(&mut FilesetDiagnostics::new(), text, &context);

        // cwd-relative, without meta/case-insensitive characters
        insta::assert_debug_snapshot!(
            parse("cwd-prefix-glob:'foo'")?,
            @r#"Pattern(PrefixPath("cur*/foo"))"#);
        insta::assert_debug_snapshot!(
            parse("prefix-glob:'.'")?,
            @r#"Pattern(PrefixPath("cur*"))"#);
        insta::assert_debug_snapshot!(
            parse("cwd-prefix-glob-i:'..'")?,
            @r#"Pattern(PrefixPath(""))"#);
        insta::assert_debug_snapshot!(
            parse("prefix-glob-i:'../_'")?,
            @r#"Pattern(PrefixPath("_"))"#);

        // cwd-relative, with meta characters
        insta::assert_debug_snapshot!(
            parse("cwd-prefix-glob:'*'")?, @r#"
        Pattern(
            PrefixGlob {
                dir: "cur*",
                pattern: PathGlobPattern {
                    glob: "*",
                    re: "(?-u)^[^/]*$",
                    ..
                },
            },
        )
        "#);

        // cwd-relative, with case-insensitive characters
        insta::assert_debug_snapshot!(
            parse("cwd-prefix-glob-i:'../foo'")?, @r#"
        Pattern(
            PrefixGlob {
                dir: "",
                pattern: PathGlobPattern {
                    glob: "foo",
                    re: "(?-u)(?i)^foo$",
                    ..
                },
            },
        )
        "#);

        // workspace-relative, without meta/case-insensitive characters
        insta::assert_debug_snapshot!(
            parse("root-prefix-glob:'foo'")?,
            @r#"Pattern(PrefixPath("foo"))"#);
        insta::assert_debug_snapshot!(
            parse("root-prefix-glob-i:'.'")?,
            @r#"Pattern(PrefixPath(""))"#);

        // workspace-relative, with meta characters
        insta::assert_debug_snapshot!(
            parse("root-prefix-glob:'*'")?, @r#"
        Pattern(
            PrefixGlob {
                dir: "",
                pattern: PathGlobPattern {
                    glob: "*",
                    re: "(?-u)^[^/]*$",
                    ..
                },
            },
        )
        "#);

        // workspace-relative, with case-insensitive characters
        insta::assert_debug_snapshot!(
            parse("root-prefix-glob-i:'_/foo'")?, @r#"
        Pattern(
            PrefixGlob {
                dir: "_",
                pattern: PathGlobPattern {
                    glob: "foo",
                    re: "(?-u)(?i)^foo$",
                    ..
                },
            },
        )
        "#);
        Ok(())
    }

    #[test]
    fn test_parse_function() -> TestResult {
        let settings = insta_settings();
        let _guard = settings.bind_to_scope();
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/ws/cur"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text| parse_maybe_bare(&mut FilesetDiagnostics::new(), text, &context);

        insta::assert_debug_snapshot!(parse("all()")?, @"All");
        insta::assert_debug_snapshot!(parse("none()")?, @"None");
        // There's no working copy to read the sparse patterns from
        insta::assert_debug_snapshot!(
            parse("sparse()").unwrap_err().kind(),
            @r#"Expression("`sparse()` is not available in this context")"#);
        insta::assert_debug_snapshot!(parse("all(x)").unwrap_err().kind(), @r#"
        InvalidArguments {
            name: "all",
            message: "Expected 0 arguments",
        }
        "#);
        insta::assert_debug_snapshot!(parse("ale()").unwrap_err().kind(), @r#"
        NoSuchFunction {
            name: "ale",
            candidates: [
                "all",
            ],
        }
        "#);
        Ok(())
    }

    #[test]
    fn test_parse_compound_expression() -> TestResult {
        let settings = insta_settings();
        let _guard = settings.bind_to_scope();
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/ws/cur"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text| parse_maybe_bare(&mut FilesetDiagnostics::new(), text, &context);

        insta::assert_debug_snapshot!(parse("~x")?, @r#"
        Difference(
            All,
            Pattern(PrefixPath("cur/x")),
        )
        "#);
        insta::assert_debug_snapshot!(parse("x|y|root:z")?, @r#"
        UnionAll(
            [
                Pattern(PrefixPath("cur/x")),
                Pattern(PrefixPath("cur/y")),
                Pattern(PrefixPath("z")),
            ],
        )
        "#);
        insta::assert_debug_snapshot!(parse("x|y&z")?, @r#"
        UnionAll(
            [
                Pattern(PrefixPath("cur/x")),
                Intersection(
                    Pattern(PrefixPath("cur/y")),
                    Pattern(PrefixPath("cur/z")),
                ),
            ],
        )
        "#);
        Ok(())
    }

    #[test]
    fn test_format_workspace_relative() -> TestResult {
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/ws"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        let parse = |text: &str| parse(&mut FilesetDiagnostics::new(), text, &context).unwrap();
        let format = |text: &str| {
            let expression = parse(text);
            let formatted = format_workspace_relative(&expression);
            assert_eq!(
                parse(&formatted),
                expression,
                "{text:?} was formatted as {formatted:?}"
            );
            formatted
        };

        insta::assert_snapshot!(format("none()"), @"none()");
        insta::assert_snapshot!(format("all()"), @"all()");
        insta::assert_snapshot!(format("."), @".");
        insta::assert_snapshot!(format("file:."), @"file:.");
        insta::assert_snapshot!(format("dir/file"), @"dir/file");
        insta::assert_snapshot!(format(r#""dir/foo bar""#), @r#""dir/foo bar""#);
        insta::assert_snapshot!(format(r#"root:"dir/foo[1]""#), @"cwd:dir/foo[1]");
        insta::assert_snapshot!(format("file:dir/file"), @"file:dir/file");
        insta::assert_snapshot!(format(r#"glob:"*.rs""#), @"glob:*.rs");
        insta::assert_snapshot!(format(r#"glob:"dir/sub/*.rs""#), @"glob:dir/sub/*.rs");
        insta::assert_snapshot!(format(r#"glob-i:"*.RS""#), @"glob-i:*.RS");
        insta::assert_snapshot!(format(r#"prefix-glob:"dir/*""#), @"prefix-glob:dir/*");
        insta::assert_snapshot!(format(r#"prefix-glob-i:"1/*""#), @"prefix-glob-i:1/*");
        insta::assert_snapshot!(format("a | b | c"), @"a | b | c");
        insta::assert_snapshot!(format("a & b ~ c"), @"a & b ~ c");
        insta::assert_snapshot!(format("a & (b ~ c)"), @"a & (b ~ c)");
        insta::assert_snapshot!(format("(a | b) & c"), @"(a | b) & c");
        insta::assert_snapshot!(format("a | b & c"), @"a | b & c");
        insta::assert_snapshot!(format("~a"), @"~a");
        insta::assert_snapshot!(format("~(a | b) & ~c"), @"~(a | b) & ~c");
        insta::assert_snapshot!(format("a ~ (b | c)"), @"a ~ (b | c)");
        insta::assert_snapshot!(
            format_workspace_relative(&FilesetExpression::UnionAll(vec![])),
            @"none()");

        // Glob characters in the directory are escaped
        let expression = FilesetExpression::pattern(FilePattern::FileGlob {
            dir: RepoPathBuf::from_internal_string("a[1]")?,
            pattern: Box::new(PathGlobPattern::parse("*.rs")?),
        });
        let formatted = format_workspace_relative(&expression);
        insta::assert_snapshot!(formatted, @"glob:a[[]1[]]/*.rs");
        let matcher = parse(&formatted).to_matcher();
        assert!(matcher.matches(RepoPath::from_internal_string("a[1]/x.rs")?));
        assert!(!matcher.matches(RepoPath::from_internal_string("a1/x.rs")?));
        Ok(())
    }

    #[test]
    fn test_format_workspace_relative_case_insensitive_glob() {
        let parse_in = |cwd: &str, text: &str| {
            let context = FilesetParseContext {
                aliases_map: &FilesetAliasesMap::new(),
                path_converter: &RepoPathUiConverter::Fs {
                    cwd: PathBuf::from(cwd),
                    base: PathBuf::from("/ws"),
                },
                working_copy: None,
            };
            parse(&mut FilesetDiagnostics::new(), text, &context).unwrap()
        };
        let matches = |expression: &FilesetExpression, path: &str| {
            let path = RepoPath::from_internal_string(path).unwrap();
            expression.to_matcher().matches(path)
        };

        // The directory is matched case-sensitively, even though the pattern
        // isn't
        let expression = parse_in("/ws/Dir", "glob-i:*.rs | ~prefix-glob-i:sub");
        let formatted = format_workspace_relative(&expression);
        insta::assert_snapshot!(
            formatted,
            @"Dir & glob-i:Dir/*.rs | ~(Dir & prefix-glob-i:Dir/sub)");
        let reparsed = parse_in("/ws", &formatted);
        for path in ["Dir/a.RS", "dir/a.rs", "Dir/SUB/a", "dir/sub/a", "a.rs"] {
            assert_eq!(
                matches(&reparsed, path),
                matches(&expression, path),
                "{path:?}"
            );
        }

        // No letters in the directory
        let expression = parse_in("/ws", r#"glob-i:"1/*.rs""#);
        insta::assert_snapshot!(format_workspace_relative(&expression), @"glob-i:1/*.rs");
    }
}
