// Copyright 2020 The Jujutsu Authors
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

//! Tools for lazily evaluating templates that produce text in a fallible
//! manner.

use std::collections::HashMap;
use std::error;
use std::fmt;
use std::fmt::Debug;
use std::io;
use std::io::Write;
use std::iter;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use async_trait::async_trait;
use bstr::BStr;
use bstr::BString;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream;
use jj_lib::backend::Signature;
use jj_lib::backend::Timestamp;
use jj_lib::config::ConfigValue;
use jj_lib::file_util;
use jj_lib::op_store::TimestampRange;
use serde::de::IntoDeserializer as _;

use crate::formatter::FormatRecorder;
use crate::formatter::Formatter;
use crate::formatter::FormatterExt as _;
use crate::formatter::LabeledScope;
use crate::formatter::PlainTextFormatter;
use crate::text_util;
use crate::time_util;

/// Represents a printable type or a compiled template.
///
/// This is analogous to [`std::fmt::Display`], but with customized error
/// handling.
pub trait Template {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()>;
}

impl Debug for dyn Template + '_ {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Template").finish_non_exhaustive()
    }
}

impl<T: Template + ?Sized> Template for &T {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        <T as Template>::format(self, formatter)
    }
}

impl<T: Template + ?Sized> Template for Box<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        <T as Template>::format(self, formatter)
    }
}

impl<T: Template + ?Sized> Template for Rc<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        <T as Template>::format(self, formatter)
    }
}

pub type BoxedTemplate = Box<dyn Template>;
/// Formattable object that can be cloned like a value.
pub type ValueTemplate = Rc<dyn Template>;

// All optional printable types should be printable, and it's unlikely to
// implement different formatting per type.
impl<T: Template> Template for Option<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        self.as_ref().map_or(Ok(()), |t| t.format(formatter))
    }
}

impl Template for BString {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        formatter.as_mut().write_all(self)
    }
}

impl Template for &BStr {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        formatter.as_mut().write_all(self)
    }
}

impl Template for PathBuf {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        // Render native path bytes directly. Serialization still follows
        // PathBuf's serde behavior, which can reject non-UTF-8 paths.
        let bytes = file_util::path_to_bytes(self).map_err(io::Error::other)?;
        formatter.as_mut().write_all(bytes)
    }
}

impl Template for Signature {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        write!(formatter.labeled("name"), "{}", self.name)?;
        if !self.name.is_empty() && !self.email.is_empty() {
            write!(formatter, " ")?;
        }
        if let Some(email) = Email::new(self.email.clone()) {
            write!(formatter, "<")?;
            email.format(formatter)?;
            write!(formatter, ">")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ConfigValueWrapper(ConfigValue);

impl ConfigValueWrapper {
    pub fn new(inner: ConfigValue) -> Self {
        // .decorated("", "") to trim leading/trailing whitespace
        Self(inner.decorated("", ""))
    }

    pub fn into_inner(self) -> ConfigValue {
        self.0
    }

    pub fn extract<'de, T: serde::Deserialize<'de>>(self) -> Result<T, TemplatePropertyError> {
        T::deserialize(self.0.into_deserializer())
            // map to err.message() because TomlError appends newline to it
            .map_err(|err| TemplatePropertyError::new(err.message()))
    }
}

impl Template for ConfigValueWrapper {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        write!(formatter, "{}", self.0)
    }
}

impl serde::Serialize for ConfigValueWrapper {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        crate::config::to_serializable_value(self.0.clone()).serialize(serializer)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub struct Email(String);

impl Email {
    pub fn new(s: String) -> Option<Self> {
        (!s.is_empty()).then_some(Self(s))
    }
}

impl AsRef<str> for Email {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<String> for Email {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<Email> for String {
    fn eq(&self, other: &Email) -> bool {
        *self == other.0
    }
}

impl Template for Email {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let (local, domain) = text_util::split_email(&self.0);
        write!(formatter.labeled("local"), "{local}")?;
        if let Some(domain) = domain {
            write!(formatter, "@")?;
            write!(formatter.labeled("domain"), "{domain}")?;
        }
        Ok(())
    }
}

// In template language, an integer value is represented as i64. However, we use
// usize here because it's more convenient to guarantee that the lower value is
// bounded to 0.
pub type SizeHint = (usize, Option<usize>);

/// Captures from a regex match, accessible by index or name.
#[derive(Clone, Debug)]
pub struct RegexCaptures {
    /// String that matches were found in.
    haystack: Vec<u8>,
    /// List of byte ranges in `haystack` for capture groups by index (with 0
    /// being the full match).
    capture_ranges: Vec<Range<usize>>,
    /// Mapping from capture group names to their index.
    names: HashMap<String, usize>,
}

impl RegexCaptures {
    pub fn new(
        haystack: Vec<u8>,
        capture_ranges: Vec<Range<usize>>,
        names: HashMap<String, usize>,
    ) -> Self {
        Self {
            haystack,
            capture_ranges,
            names,
        }
    }

    #[expect(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.capture_ranges.len()
    }

    pub fn get(&self, index: usize) -> Option<BString> {
        self.capture_ranges
            .get(index)
            .map(|range| self.haystack[range.start..range.end].into())
    }

    pub fn name(&self, name: &str) -> Option<BString> {
        self.names.get(name).and_then(|&i| self.get(i))
    }
}

impl Template for String {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        write!(formatter, "{self}")
    }
}

impl Template for &str {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        write!(formatter, "{self}")
    }
}

impl Template for Timestamp {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        match time_util::format_absolute_timestamp(self) {
            Ok(formatted) => write!(formatter, "{formatted}"),
            Err(err) => formatter.handle_error(err.into()),
        }
    }
}

impl Template for TimestampRange {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        self.start.format(formatter)?;
        write!(formatter, " - ")?;
        self.end.format(formatter)?;
        Ok(())
    }
}

impl Template for bool {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let repr = if *self { "true" } else { "false" };
        write!(formatter, "{repr}")
    }
}

impl Template for i64 {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        write!(formatter, "{self}")
    }
}

pub struct LabelTemplate<T> {
    content: T,
    labels: Vec<String>,
}

impl<T: Template> LabelTemplate<T> {
    pub fn new(content: T, labels: Vec<String>) -> Self {
        Self { content, labels }
    }
}

impl<T: Template> Template for LabelTemplate<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        format_labeled(formatter, &self.content, &self.labels)
    }
}

pub struct RawEscapeSequenceTemplate<T>(pub T);

impl<T: Template> Template for RawEscapeSequenceTemplate<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let rewrap = formatter.rewrap_fn();
        let mut raw_formatter = PlainTextFormatter::new(formatter.raw()?);
        self.0.format(&mut rewrap(&mut raw_formatter))
    }
}

/// Renders a hyperlink using OSC 8 escape sequences when supported, or a
/// fallback otherwise.
pub struct HyperlinkTemplate<T, F> {
    url: String,
    text: T,
    fallback: Option<F>,
}

impl<T, F> HyperlinkTemplate<T, F> {
    pub fn new(url: String, text: T, fallback: Option<F>) -> Self {
        Self {
            url,
            text,
            fallback,
        }
    }
}

impl<T, F> Template for HyperlinkTemplate<T, F>
where
    T: Template,
    F: Template,
{
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        if !formatter.maybe_color() {
            if let Some(fallback) = &self.fallback {
                return fallback.format(formatter);
            }
            return self.text.format(formatter);
        }

        // Write OSC 8 hyperlink via raw()
        write!(formatter.raw()?, "\x1b]8;;{}\x1b\\", self.url)?;
        self.text.format(formatter)?;
        write!(formatter.raw()?, "\x1b]8;;\x1b\\")
    }
}

/// Extracts properties and renders them in order until producing non-empty
/// output.
pub struct CoalesceCandidates<T>(pub Vec<T>);

#[async_trait(?Send)]
impl<C, T> TemplateProperty<C> for CoalesceCandidates<T>
where
    T: TemplateProperty<C>,
    T::Output: Template,
{
    type Output = CoalesceTemplate;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        let mut candidates = Vec::new();
        for property in &self.0 {
            let template = property.extract(context).await?;
            let recorded = RecordedTemplate::record(&template)?;
            let empty = recorded.is_empty();
            if empty == Some(true) {
                continue; // omit empty
            }
            candidates.push(recorded);
            if empty == Some(false) {
                break; // short-circuit at non-empty
            }
        }
        Ok(CoalesceTemplate(candidates))
    }

    fn extract_static(&self) -> Option<Self::Output> {
        None
    }
}

/// Renders the first non-empty content.
pub struct CoalesceTemplate(Vec<RecordedTemplate>);

impl Template for CoalesceTemplate {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let content = self.0.iter().find(|t| !t.is_empty_with(formatter));
        content.format(formatter)
    }
}

pub struct ConcatTemplate<T>(pub Vec<T>);

impl<T: Template> Template for ConcatTemplate<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        for template in &self.0 {
            template.format(formatter)?;
        }
        Ok(())
    }
}

/// Caches pre-rendered contents.
#[derive(Clone, Debug)]
pub struct RecordedTemplate {
    plain_content: FormatRecorder,
    color_content: FormatRecorder,
}

impl RecordedTemplate {
    /// Renders `content` into a buffer using strict error propagation.
    pub fn record<T: Template + ?Sized>(content: &T) -> io::Result<Self> {
        // While FormatRecorder captures color labels, HyperlinkTemplate
        // switches output contents based on formatter.maybe_color().
        let mut plain_content = FormatRecorder::new(false);
        let mut color_content = FormatRecorder::new(true);
        for recorder in [&mut plain_content, &mut color_content] {
            let mut wrapper = TemplateFormatter::new(recorder, propagate_property_error);
            content.format(&mut wrapper)?;
        }
        Ok(Self {
            plain_content,
            color_content,
        })
    }

    fn is_empty(&self) -> Option<bool> {
        let e1 = self.plain_content.data().is_empty();
        let e2 = self.color_content.data().is_empty();
        (e1 == e2).then_some(e1)
    }

    fn is_empty_with(&self, formatter: &TemplateFormatter) -> bool {
        match formatter.maybe_color() {
            false => self.plain_content.data().is_empty(),
            true => self.color_content.data().is_empty(),
        }
    }

    /// Transforms contents with the given rendering function.
    pub async fn reformat<F>(&self, mut f: F) -> Result<Self, TemplatePropertyError>
    where
        F: AsyncFnMut(&mut TemplateFormatter, &FormatRecorder) -> Result<(), TemplatePropertyError>,
    {
        let mut plain_content = FormatRecorder::new(false);
        let mut color_content = FormatRecorder::new(true);
        for (recorder, source) in [
            (&mut plain_content, &self.plain_content),
            (&mut color_content, &self.color_content),
        ] {
            let mut wrapper = TemplateFormatter::new(recorder, propagate_property_error);
            f(&mut wrapper, source).await?;
        }
        Ok(Self {
            plain_content,
            color_content,
        })
    }
}

impl Template for RecordedTemplate {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        match formatter.maybe_color() {
            false => self.plain_content.replay(formatter.as_mut()),
            true => self.color_content.replay(formatter.as_mut()),
        }
    }
}

/// Renders the content to buffer, and transforms it without losing labels.
pub struct ReformatTemplate<T, F> {
    content: T,
    reformat: F,
}

impl<T, F> ReformatTemplate<T, F> {
    pub fn new(content: T, reformat: F) -> Self
    where
        T: Template,
        F: Fn(&mut TemplateFormatter, &FormatRecorder) -> io::Result<()>,
    {
        Self { content, reformat }
    }
}

impl<T, F> Template for ReformatTemplate<T, F>
where
    T: Template,
    F: Fn(&mut TemplateFormatter, &FormatRecorder) -> io::Result<()>,
{
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let rewrap = formatter.rewrap_fn();
        let mut recorder = FormatRecorder::new(formatter.maybe_color());
        self.content.format(&mut rewrap(&mut recorder))?;
        (self.reformat)(formatter, &recorder)
    }
}

/// Like `ConcatTemplate`, but inserts a separator between contents.
pub struct JoinTemplate<S, T> {
    separator: S,
    contents: Vec<T>,
}

impl<S, T> JoinTemplate<S, T> {
    pub fn new(separator: S, contents: Vec<T>) -> Self
    where
        S: Template,
        T: Template,
    {
        Self {
            separator,
            contents,
        }
    }
}

impl<S, T> Template for JoinTemplate<S, T>
where
    S: Template,
    T: Template,
{
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        format_joined(formatter, &self.contents, &self.separator)
    }
}

/// Like `JoinTemplate`, but ignores empty contents.
pub struct SeparateTemplate<S, T> {
    separator: S,
    contents: Vec<T>,
}

impl<S, T> SeparateTemplate<S, T> {
    pub fn new(separator: S, contents: Vec<T>) -> Self
    where
        S: Template,
        T: Template,
    {
        Self {
            separator,
            contents,
        }
    }
}

impl<S, T> Template for SeparateTemplate<S, T>
where
    S: Template,
    T: Template,
{
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let record_non_empty = record_non_empty_fn(formatter);
        let content_recorders = self.contents.iter().filter_map(record_non_empty);
        format_joined_with(
            formatter,
            content_recorders,
            &self.separator,
            |formatter, recorder| recorder?.replay(formatter.as_mut()),
        )
    }
}

/// Wrapper around an error occurred during template evaluation.
#[derive(Clone, Debug)]
pub struct TemplatePropertyError(pub Arc<dyn error::Error + Send + Sync>);

impl TemplatePropertyError {
    pub fn new(err: impl Into<Box<dyn error::Error + Send + Sync>>) -> Self {
        Self(Arc::from(err.into()))
    }
}

// Implements conversion from any error type to support `expr?` in function
// binding. This type doesn't implement `std::error::Error` instead.
// <https://github.com/dtolnay/anyhow/issues/25#issuecomment-544140480>
impl<E> From<E> for TemplatePropertyError
where
    E: error::Error + Send + Sync + 'static,
{
    fn from(err: E) -> Self {
        Self(Arc::new(err))
    }
}

/// Lazily evaluated value which can fail to evaluate.
#[async_trait(?Send)]
pub trait TemplateProperty<C> {
    type Output;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError>;
    fn extract_static(&self) -> Option<Self::Output>;
}

#[async_trait(?Send)]
impl<C, P: TemplateProperty<C> + ?Sized> TemplateProperty<C> for Box<P> {
    type Output = <P as TemplateProperty<C>>::Output;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        <P as TemplateProperty<C>>::extract(self, context).await
    }

    fn extract_static(&self) -> Option<Self::Output> {
        <P as TemplateProperty<C>>::extract_static(self)
    }
}

#[async_trait(?Send)]
impl<C, P: TemplateProperty<C>> TemplateProperty<C> for Option<P> {
    type Output = Option<P::Output>;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        match self {
            Some(property) => property.extract(context).await.map(Some),
            None => Ok(None),
        }
    }

    fn extract_static(&self) -> Option<Self::Output> {
        match self {
            Some(property) => property.extract_static().map(Some),
            None => Some(None),
        }
    }
}

// Implement TemplateProperty for tuples
macro_rules! tuple_impls {
    ($( ( $($n:tt $T:ident),+ ) )+) => {
        $(
            #[async_trait(?Send)]
            impl<C, $($T: TemplateProperty<C>,)+> TemplateProperty<C> for ($($T,)+) {
                type Output = ($($T::Output,)+);

                async fn extract(
                    &self,
                    context: &C,
                ) -> Result<Self::Output, TemplatePropertyError> {
                    Ok(($(self.$n.extract(context).await?,)+))
                }

                fn extract_static(&self) -> Option<Self::Output> {
                    Some(($(self.$n.extract_static()?,)+))
                }
            }
        )+
    }
}

tuple_impls! {
    (0 T0)
    (0 T0, 1 T1)
    (0 T0, 1 T1, 2 T2)
    (0 T0, 1 T1, 2 T2, 3 T3)
}

/// Type-erased [`TemplateProperty`].
pub type BoxedTemplateProperty<'a, C, O> = Box<dyn TemplateProperty<C, Output = O> + 'a>;

/// [`TemplateProperty`] adapters that are useful when implementing methods.
pub trait TemplatePropertyExt<C>: TemplateProperty<C> {
    /// Translates to a property that will apply fallible `function` to an
    /// extracted value.
    fn and_then<O, F>(self, function: F) -> TemplateFunction<Self, F>
    where
        Self: Sized,
        F: Fn(Self::Output) -> Result<O, TemplatePropertyError>,
    {
        TemplateFunction::new(self, function)
    }

    /// Translates to a property that will apply `function` to an extracted
    /// value, leaving `Err` untouched.
    fn map<O, F>(self, function: F) -> impl TemplateProperty<C, Output = O>
    where
        Self: Sized,
        F: Fn(Self::Output) -> O,
    {
        TemplateFunction::new(self, move |value| Ok(function(value)))
    }

    /// Translates to a property that will apply async `function` to an
    /// extracted value.
    fn and_then_async<O, F>(self, function: F) -> impl TemplateProperty<C, Output = O>
    where
        Self: Sized,
        F: AsyncFn(Self::Output) -> Result<O, TemplatePropertyError>,
    {
        TemplateContextFunction::new(self, async move |_, value| function(value).await)
    }

    /// Translates to a property that will apply async `function` to an
    /// extracted value, forwarding runtime `context`.
    fn with_context<O, F>(self, function: F) -> TemplateContextFunction<Self, F>
    where
        Self: Sized,
        F: AsyncFn(&C, Self::Output) -> Result<O, TemplatePropertyError>,
    {
        TemplateContextFunction::new(self, function)
    }

    /// Translates to a property that will unwrap an extracted `Some` value of
    /// the specified option `type_name`, mapping `None` to `Err`.
    fn try_unwrap<O>(self, type_name: &str) -> impl TemplateProperty<C, Output = O>
    where
        Self: TemplateProperty<C, Output = Option<O>> + Sized,
    {
        self.and_then(move |opt| {
            opt.ok_or_else(|| TemplatePropertyError::new(format!("No value set to {type_name}")))
        })
    }

    /// Converts this property into byte string property.
    fn into_plain_text(self) -> impl TemplateProperty<C, Output = BString>
    where
        Self: Sized,
        Self::Output: Template,
    {
        self.and_then(|template| format_to_plain_text(&template))
    }

    /// Converts this property into serialize property.
    fn into_serialize(self) -> impl TemplateProperty<C, Output = BoxedSerialize>
    where
        Self: Sized,
        Self::Output: serde::Serialize + 'static,
    {
        self.map(|value| Box::new(value) as BoxedSerialize)
    }

    /// Converts this property into `ValueTemplate` property.
    fn into_value_template(self) -> impl TemplateProperty<C, Output = ValueTemplate>
    where
        Self: Sized,
        Self::Output: Template + 'static,
    {
        self.map(|value| Rc::new(value) as ValueTemplate)
    }

    /// Converts this property into boxed trait object.
    fn into_dyn<'a>(self) -> BoxedTemplateProperty<'a, C, Self::Output>
    where
        Self: Sized + 'a,
    {
        Box::new(self)
    }
}

impl<C, P: TemplateProperty<C> + ?Sized> TemplatePropertyExt<C> for P {}

/// Adapter that wraps literal value in `TemplateProperty`.
pub struct Literal<O>(pub O);

#[async_trait(?Send)]
impl<C, O: Clone> TemplateProperty<C> for Literal<O> {
    type Output = O;

    async fn extract(&self, _context: &C) -> Result<Self::Output, TemplatePropertyError> {
        Ok(self.0.clone())
    }

    fn extract_static(&self) -> Option<Self::Output> {
        Some(self.0.clone())
    }
}

pub type BoxedSerialize = Box<dyn erased_serde::Serialize>;

/// Wrapper for `(key, value)` property pairs that can be evaluated to
/// serializable objects.
pub struct SerializeMapProperty<'a, C> {
    entries: Vec<(
        BoxedTemplateProperty<'a, C, BoxedSerialize>,
        BoxedTemplateProperty<'a, C, BoxedSerialize>,
    )>,
}

impl<'a, C> SerializeMapProperty<'a, C> {
    pub fn new(
        entries: Vec<(
            BoxedTemplateProperty<'a, C, BoxedSerialize>,
            BoxedTemplateProperty<'a, C, BoxedSerialize>,
        )>,
    ) -> Self {
        SerializeMapProperty { entries }
    }
}

#[async_trait(?Send)]
impl<C> TemplateProperty<C> for SerializeMapProperty<'_, C> {
    type Output = SerializeMap;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        let entries = stream::iter(&self.entries)
            .then(|e| e.extract(context))
            .try_collect()
            .await?;
        Ok(SerializeMap { entries })
    }

    fn extract_static(&self) -> Option<Self::Output> {
        // Implementable, but a static serialization map is unlikely.
        None
    }
}

/// Wrapper for serializable `(key, value)` pairs.
pub struct SerializeMap {
    entries: Vec<(BoxedSerialize, BoxedSerialize)>,
}

impl serde::Serialize for SerializeMap {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_map(self.entries.iter().map(|(k, v)| (k, v)))
    }
}

/// Extracts either `then_arm` or `else_arm` lazily based on `condition`.
pub struct ConditionalProperty<P, Q, R> {
    pub condition: P,
    pub then_arm: Q,
    pub else_arm: R,
}

#[async_trait(?Send)]
impl<C, P, Q, R> TemplateProperty<C> for ConditionalProperty<P, Q, R>
where
    P: TemplateProperty<C, Output = bool>,
    Q: TemplateProperty<C>,
    R: TemplateProperty<C, Output = Q::Output>,
{
    type Output = Q::Output;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        match self.condition.extract(context).await? {
            true => self.then_arm.extract(context).await,
            false => self.else_arm.extract(context).await,
        }
    }

    fn extract_static(&self) -> Option<Self::Output> {
        match self.condition.extract_static()? {
            true => self.then_arm.extract_static(),
            false => self.else_arm.extract_static(),
        }
    }
}

/// Property extraction result whose error can be handled later.
///
/// When formatted as a template, an error is handled by the formatter.
#[derive(Clone, Debug)]
pub struct CapturedResult<T>(pub Result<T, TemplatePropertyError>);

// Result<T, _> doesn't directly implement Template to prevent .extract()
// results from being captured by mistake.
impl<T: Template> Template for CapturedResult<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        match &self.0 {
            Ok(template) => template.format(formatter),
            Err(err) => formatter.handle_error(err.clone()),
        }
    }
}

/// Extracts all properties and captures each result, including errors.
pub struct CaptureResults<T>(pub Vec<T>);

#[async_trait(?Send)]
impl<C, T: TemplateProperty<C>> TemplateProperty<C> for CaptureResults<T> {
    type Output = Vec<CapturedResult<T::Output>>;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        Ok(stream::iter(&self.0)
            .then(|p| p.extract(context))
            .map(CapturedResult)
            .collect()
            .await)
    }

    fn extract_static(&self) -> Option<Self::Output> {
        // Simply stop static extraction if inner properties have errors.
        self.0
            .iter()
            .map(|p| p.extract_static().map(|v| CapturedResult(Ok(v))))
            .collect()
    }
}

/// Extracts all properties, fails fast on the first error.
pub struct CollectList<T>(pub Vec<T>);

#[async_trait(?Send)]
impl<C, T: TemplateProperty<C>> TemplateProperty<C> for CollectList<T> {
    type Output = Vec<T::Output>;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        stream::iter(&self.0)
            .then(|p| p.extract(context))
            .try_collect()
            .await
    }

    fn extract_static(&self) -> Option<Self::Output> {
        self.0.iter().map(|p| p.extract_static()).collect()
    }
}

/// Attempts to render or extract contents in order, returns the first
/// successful output.
pub struct TryList<T>(Vec<T>);

impl<T> TryList<T> {
    pub fn new(contents: Vec<T>) -> Self {
        assert!(!contents.is_empty());
        Self(contents)
    }
}

impl<T: Template> Template for TryList<T> {
    fn format(&self, formatter: &mut TemplateFormatter) -> io::Result<()> {
        let (last, contents) = self.0.split_last().unwrap();
        if let Some(recorder) = contents.iter().find_map(|content| {
            let mut recorder = FormatRecorder::new(formatter.maybe_color());
            let mut wrapper = TemplateFormatter::new(&mut recorder, propagate_property_error);
            content.format(&mut wrapper).is_ok().then_some(recorder)
        }) {
            recorder.replay(formatter.as_mut())
        } else {
            last.format(formatter) // render the last error normally
        }
    }
}

#[async_trait(?Send)]
impl<C, T: TemplateProperty<C>> TemplateProperty<C> for TryList<T> {
    type Output = T::Output;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        let (last, contents) = self.0.split_last().unwrap();
        for p in contents {
            if let Ok(value) = p.extract(context).await {
                return Ok(value);
            }
        }
        last.extract(context).await // propagate the last error
    }

    fn extract_static(&self) -> Option<Self::Output> {
        // Inner None does not indicate extraction failure.
        None
    }
}

/// Adapter to apply fallible `function` to the `property`.
///
/// This is usually created by `TemplatePropertyExt::and_then()`/`map()`.
pub struct TemplateFunction<P, F> {
    pub property: P,
    pub function: F,
}

impl<P, F> TemplateFunction<P, F> {
    pub fn new<C, O>(property: P, function: F) -> Self
    where
        P: TemplateProperty<C>,
        F: Fn(P::Output) -> Result<O, TemplatePropertyError>,
    {
        Self { property, function }
    }
}

#[async_trait(?Send)]
impl<C, O, P, F> TemplateProperty<C> for TemplateFunction<P, F>
where
    P: TemplateProperty<C>,
    F: Fn(P::Output) -> Result<O, TemplatePropertyError>,
{
    type Output = O;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        (self.function)(self.property.extract(context).await?)
    }

    fn extract_static(&self) -> Option<Self::Output> {
        (self.function)(self.property.extract_static()?).ok()
    }
}

/// Like [`TemplateFunction`], but forwards runtime `context`.
pub struct TemplateContextFunction<P, F> {
    property: P,
    function: F,
}

impl<P, F> TemplateContextFunction<P, F> {
    pub fn new<C, O>(property: P, function: F) -> Self
    where
        P: TemplateProperty<C>,
        F: AsyncFn(&C, P::Output) -> Result<O, TemplatePropertyError>,
    {
        Self { property, function }
    }
}

#[async_trait(?Send)]
impl<C, O, P, F> TemplateProperty<C> for TemplateContextFunction<P, F>
where
    P: TemplateProperty<C>,
    F: AsyncFn(&C, P::Output) -> Result<O, TemplatePropertyError>,
{
    type Output = O;

    async fn extract(&self, context: &C) -> Result<Self::Output, TemplatePropertyError> {
        (self.function)(context, self.property.extract(context).await?).await
    }

    fn extract_static(&self) -> Option<Self::Output> {
        None
    }
}

/// Renders a compiled template using a supplied context.
pub struct TemplateRenderer<'a, C> {
    property: BoxedTemplateProperty<'a, C, BoxedTemplate>,
    labels: Vec<String>,
}

impl<'a, C> TemplateRenderer<'a, C> {
    pub fn new(property: BoxedTemplateProperty<'a, C, BoxedTemplate>) -> Self {
        Self {
            property,
            labels: Vec::new(),
        }
    }

    /// Returns renderer that will format template with the given `labels`.
    ///
    /// This is equivalent to wrapping the content template with `label()`
    /// function. For example,
    /// `content.labeled(["foo", "bar"]).labeled(["baz"])` can be expressed as
    /// `label("baz", label("foo bar", content))` in template.
    pub fn labeled<S: Into<String>>(mut self, labels: impl IntoIterator<Item = S>) -> Self {
        self.labels.splice(0..0, labels.into_iter().map(Into::into));
        self
    }

    pub async fn format(&self, context: &C, formatter: &mut dyn Formatter) -> io::Result<()> {
        let template = CapturedResult(self.property.extract(context).await);
        let mut wrapper = TemplateFormatter::new(formatter, format_property_error_inline);
        format_labeled(&mut wrapper, &template, &self.labels)
    }

    /// Renders template into buffer ignoring any color labels.
    ///
    /// The output is usually UTF-8, but it can contain arbitrary bytes such as
    /// file content.
    pub async fn format_plain_text(&self, context: &C) -> Vec<u8> {
        let mut output = Vec::new();
        self.format(context, &mut PlainTextFormatter::new(&mut output))
            .await
            .expect("write() to vec backed formatter should never fail");
        output
    }
}

/// Wrapper to pass around `Formatter` and error handler.
pub struct TemplateFormatter<'a> {
    formatter: &'a mut dyn Formatter,
    error_handler: PropertyErrorHandler,
}

impl<'a> TemplateFormatter<'a> {
    fn new(formatter: &'a mut dyn Formatter, error_handler: PropertyErrorHandler) -> Self {
        Self {
            formatter,
            error_handler,
        }
    }

    /// Returns function that wraps another `Formatter` with the current error
    /// handling strategy.
    ///
    /// This does not borrow `self` so the underlying formatter can be mutably
    /// borrowed.
    pub fn rewrap_fn(&self) -> impl Fn(&mut dyn Formatter) -> TemplateFormatter<'_> + use<> {
        let error_handler = self.error_handler;
        move |formatter| TemplateFormatter::new(formatter, error_handler)
    }

    pub fn raw(&mut self) -> io::Result<Box<dyn Write + '_>> {
        self.formatter.raw()
    }

    pub fn labeled(&mut self, label: &str) -> LabeledScope<&mut (dyn Formatter + 'a)> {
        self.formatter.labeled(label)
    }

    pub fn push_label(&mut self, label: &str) {
        self.formatter.push_label(label);
    }

    pub fn pop_label(&mut self) {
        self.formatter.pop_label();
    }

    pub fn maybe_color(&self) -> bool {
        self.formatter.maybe_color()
    }

    pub fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> io::Result<()> {
        self.formatter.write_fmt(args)
    }

    /// Handles the given template property evaluation error.
    ///
    /// This usually prints the given error inline, and returns `Ok`. It's up to
    /// caller to decide whether or not to continue template processing on `Ok`.
    /// For example, `if(cond, ..)` expression will terminate if the `cond`
    /// failed to evaluate, whereas `concat(x, y, ..)` will continue processing.
    ///
    /// If `Err` is returned, the error should be propagated.
    pub fn handle_error(&mut self, err: TemplatePropertyError) -> io::Result<()> {
        (self.error_handler)(self.formatter, err)
    }
}

impl<'a> AsMut<dyn Formatter + 'a> for TemplateFormatter<'a> {
    fn as_mut(&mut self) -> &mut (dyn Formatter + 'a) {
        self.formatter
    }
}

pub fn format_joined<I, S>(
    formatter: &mut TemplateFormatter,
    contents: I,
    separator: S,
) -> io::Result<()>
where
    I: IntoIterator,
    I::Item: Template,
    S: Template,
{
    format_joined_with(formatter, contents, separator, |formatter, item| {
        item.format(formatter)
    })
}

fn format_joined_with<I, S, F>(
    formatter: &mut TemplateFormatter,
    contents: I,
    separator: S,
    mut format_item: F,
) -> io::Result<()>
where
    I: IntoIterator,
    S: Template,
    F: FnMut(&mut TemplateFormatter, I::Item) -> io::Result<()>,
{
    let mut contents_iter = contents.into_iter().fuse();
    if let Some(item) = contents_iter.next() {
        format_item(formatter, item)?;
    }
    for item in contents_iter {
        separator.format(formatter)?;
        format_item(formatter, item)?;
    }
    Ok(())
}

fn format_labeled<T: Template + ?Sized>(
    formatter: &mut TemplateFormatter,
    content: &T,
    labels: &[String],
) -> io::Result<()> {
    for label in labels {
        formatter.push_label(label);
    }
    content.format(formatter)?;
    for _label in labels {
        formatter.pop_label();
    }
    Ok(())
}

fn format_to_plain_text<T: Template + ?Sized>(
    template: &T,
) -> Result<BString, TemplatePropertyError> {
    let mut output = vec![];
    let mut formatter = PlainTextFormatter::new(&mut output);
    let mut wrapper = TemplateFormatter::new(&mut formatter, propagate_property_error);
    template.format(&mut wrapper)?;
    Ok(BString::new(output))
}

type PropertyErrorHandler = fn(&mut dyn Formatter, TemplatePropertyError) -> io::Result<()>;

/// Prints property evaluation error as inline template output.
fn format_property_error_inline(
    formatter: &mut dyn Formatter,
    err: TemplatePropertyError,
) -> io::Result<()> {
    let TemplatePropertyError(err) = &err;
    let mut formatter = formatter.labeled("error");
    write!(formatter, "<")?;
    write!(formatter.labeled("heading"), "Error: ")?;
    write!(formatter, "{err}")?;
    for err in iter::successors(err.source(), |err| err.source()) {
        write!(formatter, ": {err}")?;
    }
    write!(formatter, ">")?;
    Ok(())
}

fn propagate_property_error(
    _formatter: &mut dyn Formatter,
    err: TemplatePropertyError,
) -> io::Result<()> {
    Err(io::Error::other(err.0))
}

/// Creates function that renders a template to buffer and returns the buffer
/// only if it isn't empty.
///
/// This inherits the error handling strategy from the given `formatter`.
fn record_non_empty_fn<T: Template + ?Sized>(
    formatter: &TemplateFormatter,
    // TODO: T doesn't have to be captured, but "currently, all type parameters
    // are required to be mentioned in the precise captures list" as of rustc
    // 1.85.0.
) -> impl Fn(&T) -> Option<io::Result<FormatRecorder>> + use<T> {
    let rewrap = formatter.rewrap_fn();
    let maybe_color = formatter.maybe_color();
    move |template| {
        let mut recorder = FormatRecorder::new(maybe_color);
        match template.format(&mut rewrap(&mut recorder)) {
            Ok(()) if recorder.data().is_empty() => None, // omit empty content
            Ok(()) => Some(Ok(recorder)),
            Err(e) => Some(Err(e)),
        }
    }
}
