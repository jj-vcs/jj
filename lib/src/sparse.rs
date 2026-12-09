// Copyright 2026 The Jujutsu Authors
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

//! Sparse patterns as an ordered list of rules.

use std::iter;
use std::slice;

use itertools::Itertools as _;

use crate::fileset::FilesetExpression;

/// Whether a sparse rule selects or deselects paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SparseRuleKind {
    /// Selects the matched paths.
    Include,
    /// Deselects the matched paths.
    Exclude,
}

/// Rule that selects or deselects the paths matched by an expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SparseRule {
    /// Whether the rule selects or deselects paths.
    pub kind: SparseRuleKind,
    /// Paths the rule applies to.
    pub expression: FilesetExpression,
}

impl SparseRule {
    /// Rule that selects the paths matched by `expression`.
    pub fn include(expression: FilesetExpression) -> Self {
        Self {
            kind: SparseRuleKind::Include,
            expression,
        }
    }

    /// Rule that deselects the paths matched by `expression`.
    pub fn exclude(expression: FilesetExpression) -> Self {
        Self {
            kind: SparseRuleKind::Exclude,
            expression,
        }
    }
}

/// Sparse patterns as an ordered list of rules.
///
/// Starting from no paths, each rule selects or deselects the paths matched by
/// its expression, so the last rule matching a path decides whether the path
/// is selected.
///
/// The rules can be converted to a [`FilesetExpression`] and back, so they
/// don't need to be stored separately.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SparseRules {
    rules: Vec<SparseRule>,
}

impl SparseRules {
    /// Creates rules selecting no paths.
    pub fn new() -> Self {
        Self::default()
    }

    /// Splits `expression` into rules.
    ///
    /// For an expression built by [`Self::into_expression()`], this returns
    /// the rules it was built from.
    pub fn from_expression(expression: FilesetExpression) -> Self {
        let mut rules = Self::new();
        rules.push(SparseRule::include(expression));
        rules
    }

    /// Builds an expression matching the paths selected by the rules.
    ///
    /// Consecutive rules of the same kind are combined into a union, so that
    /// for example many exclusions are matched by a single matcher.
    pub fn into_expression(self) -> FilesetExpression {
        let mut selected = FilesetExpression::none();
        for (kind, rules) in &self.rules.into_iter().chunk_by(|rule| rule.kind) {
            let expressions = rules.map(|rule| rule.expression);
            selected = match (kind, selected) {
                (SparseRuleKind::Include, FilesetExpression::None) => {
                    FilesetExpression::union_all(expressions.collect())
                }
                (SparseRuleKind::Include, selected) => {
                    FilesetExpression::UnionAll(iter::once(selected).chain(expressions).collect())
                }
                (SparseRuleKind::Exclude, selected) => {
                    selected.difference(FilesetExpression::union_all(expressions.collect()))
                }
            };
        }
        selected
    }

    /// Iterates over the rules in the order they're applied.
    pub fn iter(&self) -> slice::Iter<'_, SparseRule> {
        self.rules.iter()
    }

    /// Appends `rule`.
    ///
    /// A rule for a union is split into a rule per operand. So is a rule
    /// including a difference if it's the first rule.
    pub fn push(&mut self, rule: SparseRule) {
        let SparseRule { kind, expression } = rule;
        match expression {
            FilesetExpression::None => {}
            FilesetExpression::UnionAll(expressions) => {
                self.extend(
                    expressions
                        .into_iter()
                        .map(|expression| SparseRule { kind, expression }),
                );
            }
            FilesetExpression::Difference(lhs, rhs)
                if kind == SparseRuleKind::Include && self.rules.is_empty() =>
            {
                self.push(SparseRule::include(*lhs));
                self.push(SparseRule::exclude(*rhs));
            }
            expression => self.rules.push(SparseRule { kind, expression }),
        }
    }
}

impl Extend<SparseRule> for SparseRules {
    fn extend<T: IntoIterator<Item = SparseRule>>(&mut self, iter: T) {
        for rule in iter {
            self.push(rule);
        }
    }
}

impl FromIterator<SparseRule> for SparseRules {
    fn from_iter<T: IntoIterator<Item = SparseRule>>(iter: T) -> Self {
        let mut rules = Self::new();
        rules.extend(iter);
        rules
    }
}

impl<'a> IntoIterator for &'a SparseRules {
    type Item = &'a SparseRule;
    type IntoIter = slice::Iter<'a, SparseRule>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::path::PathBuf;

    use super::*;
    use crate::fileset;
    use crate::fileset::FilesetAliasesMap;
    use crate::fileset::FilesetDiagnostics;
    use crate::fileset::FilesetParseContext;
    use crate::ui_path::RepoPathUiConverter;

    fn parse(text: &str) -> FilesetExpression {
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/ws"),
                base: PathBuf::from("/ws"),
            },
            working_copy: None,
        };
        fileset::parse(&mut FilesetDiagnostics::new(), text, &context).unwrap()
    }

    fn format_rules(rules: &SparseRules) -> String {
        let mut text = String::new();
        for SparseRule { kind, expression } in rules {
            let marker = match kind {
                SparseRuleKind::Include => '+',
                SparseRuleKind::Exclude => '-',
            };
            let expression = fileset::format_workspace_relative(expression);
            writeln!(text, "{marker} {expression}").unwrap();
        }
        text
    }

    #[test]
    fn test_from_expression() {
        let format = |text: &str| {
            let rules = SparseRules::from_expression(parse(text));
            let expression = rules.clone().into_expression();
            assert_eq!(SparseRules::from_expression(expression), rules, "{text:?}");
            format_rules(&rules)
        };

        insta::assert_snapshot!(format("none()"), @"");
        insta::assert_snapshot!(format("all()"), @"+ all()");
        insta::assert_snapshot!(format("a | b"), @"
        + a
        + b
        ");
        insta::assert_snapshot!(format("~build | build/config"), @"
        + all()
        - build
        + build/config
        ");
        insta::assert_snapshot!(format("(a ~ b) & c | d"), @"
        + a ~ b & c
        + d
        ");
        insta::assert_snapshot!(format("a ~ (a/b | a/c) ~ a/d"), @"
        + a
        - a/b
        - a/c
        - a/d
        ");
        insta::assert_snapshot!(format("(a ~ a/b | c) ~ (a/c ~ a/c/d) | f ~ f/g"), @"
        + a
        - a/b
        + c
        - a/c ~ a/c/d
        + f ~ f/g
        ");
    }

    #[test]
    fn test_into_expression() {
        let to_expression = |rules: Vec<SparseRule>| {
            let rules = SparseRules::from_iter(rules);
            fileset::format_workspace_relative(&rules.into_expression())
        };
        let a = || parse("a");
        let b = || parse("b");

        insta::assert_snapshot!(to_expression(vec![]), @"none()");
        insta::assert_snapshot!(
            to_expression(vec![SparseRule::include(a()), SparseRule::include(b())]),
            @"a | b");
        insta::assert_snapshot!(
            to_expression(vec![
                SparseRule::include(a()),
                SparseRule::exclude(parse("a/b")),
                SparseRule::include(parse("c")),
            ]),
            @"a ~ a/b | c");
        insta::assert_snapshot!(
            to_expression(vec![
                SparseRule::include(a()),
                SparseRule::include(parse("b ~ b/c")),
                SparseRule::exclude(parse("a/d | b/e")),
            ]),
            @"(a | b ~ b/c) ~ (a/d | b/e)");
    }
}
