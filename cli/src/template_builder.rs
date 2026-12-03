// Copyright 2020-2023 The Jujutsu Authors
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

use std::assert_matches;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io;
use std::iter;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

use bstr::BString;
use bstr::ByteSlice as _;
use itertools::Itertools as _;
use jj_lib::backend::Signature;
use jj_lib::backend::Timestamp;
use jj_lib::config::ConfigGetResultExt as _;
use jj_lib::config::ConfigNamePathBuf;
use jj_lib::content_hash::blake2b_hash;
use jj_lib::dsl_util::AliasId;
use jj_lib::file_util;
use jj_lib::hex_util;
use jj_lib::op_store::TimestampRange;
use jj_lib::settings::UserSettings;
use jj_lib::str_util::StringPattern;
use jj_lib::template_parser;
use jj_lib::template_parser::BinaryOp;
use jj_lib::template_parser::ExpressionKind;
use jj_lib::template_parser::ExpressionNode;
use jj_lib::template_parser::FunctionCallNode;
use jj_lib::template_parser::LambdaNode;
use jj_lib::template_parser::TemplateAliasesMap;
use jj_lib::template_parser::TemplateDiagnostics;
use jj_lib::template_parser::TemplateParseError;
use jj_lib::template_parser::TemplateParseErrorKind;
use jj_lib::template_parser::TemplateParseResult;
use jj_lib::template_parser::UnaryOp;
use jj_lib::time_util::DatePattern;

use crate::formatter::FormatRecorder;
use crate::formatter::Formatter;
use crate::template_value::AnyTemplateTypeOps;
use crate::template_value::OpaqueTemplateValue;
use crate::template_value::TemplateTypeRegistry;
use crate::template_value::TemplateValue;
use crate::template_value::TemplateValueExtractionError;
use crate::template_value::TemplateValueList;
use crate::template_value::TemplateValueRepr;
use crate::template_value::TemplateValueType;
use crate::template_value::TemplateValueTypeSpec;
use crate::templater::BoxedSerializeProperty;
use crate::templater::BoxedTemplateProperty;
use crate::templater::CoalesceTemplate;
use crate::templater::ConcatTemplate;
use crate::templater::ConditionalTemplate;
use crate::templater::ConfigValueWrapper;
use crate::templater::Email;
use crate::templater::HyperlinkTemplate;
use crate::templater::JoinTemplate;
use crate::templater::LabelTemplate;
use crate::templater::ListPropertyTemplate;
use crate::templater::ListTemplate;
use crate::templater::Literal;
use crate::templater::NoTemplateBooleanCast;
use crate::templater::OptionalTemplateValue;
use crate::templater::PlainTextFormattedProperty;
use crate::templater::PropertyPlaceholder;
use crate::templater::RawEscapeSequenceTemplate;
use crate::templater::ReformatTemplate;
use crate::templater::RegexCaptures;
use crate::templater::SeparateTemplate;
use crate::templater::SerializeMapProperty;
use crate::templater::SizeHint;
use crate::templater::Template;
use crate::templater::TemplateFormatter;
use crate::templater::TemplateProperty;
use crate::templater::TemplatePropertyError;
use crate::templater::TemplatePropertyExt as _;
use crate::templater::TemplateRenderer;
use crate::templater::TryList;
use crate::text_util;
use crate::text_util::write_replaced;
use crate::time_util;

/// Callbacks to build usage-context-specific evaluation objects from AST nodes.
///
/// This is used to implement different meanings of `self` or different
/// globally available functions in the template language depending on the
/// context in which it is invoked.
pub trait TemplateLanguage<'a> {
    fn settings(&self) -> &UserSettings;

    /// Returns the working directory for filesystem path template methods.
    fn current_dir(&self) -> &Path;

    fn type_registry(&self) -> &Rc<TemplateTypeRegistry>;
    fn symbol_table(&self) -> &TemplateSymbolTable<'a, Self>;
}

impl OpaqueTemplateValue for ConfigValueWrapper {}
impl OpaqueTemplateValue for PathBuf {}
impl OpaqueTemplateValue for Signature {}
impl OpaqueTemplateValue for Email {}
impl OpaqueTemplateValue for SizeHint {}
impl OpaqueTemplateValue for RegexCaptures {}
impl OpaqueTemplateValue for Timestamp {}
impl OpaqueTemplateValue for TimestampRange {}

impl NoTemplateBooleanCast for i64 {}
impl NoTemplateBooleanCast for ConfigValueWrapper {}
impl NoTemplateBooleanCast for PathBuf {}
impl NoTemplateBooleanCast for Signature {}
impl NoTemplateBooleanCast for SizeHint {}
impl NoTemplateBooleanCast for RegexCaptures {}
impl NoTemplateBooleanCast for Timestamp {}
impl NoTemplateBooleanCast for TimestampRange {}

pub struct ValueProperty<'a> {
    ty_spec: TemplateValueTypeSpec,
    property: BoxedTemplateProperty<'a, TemplateValueRepr>,
}

impl<'a> ValueProperty<'a> {
    fn new<O: TemplateValue>(property: impl TemplateProperty<Output = O> + 'a) -> Self {
        ValueProperty {
            ty_spec: TemplateValueTypeSpec::Type(O::value_type()),
            property: property.map(O::into_repr).into_dyn(),
        }
    }

    fn try_into_byte_string(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, BString>, Self> {
        let Self { ty_spec, property } = self;
        try_unwrap_value_property_or_default::<BString>(&ty_spec, property, registry)
            .map_err(|property| Self { ty_spec, property })
    }

    fn try_into_string(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, String>, Self> {
        let Self { ty_spec, property } = self;
        try_unwrap_value_property_or_default::<String>(&ty_spec, property, registry)
            .map_err(|property| Self { ty_spec, property })
    }

    fn try_into_boolean(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Result<BoxedTemplateProperty<'a, bool>, Self> {
        match &self.ty_spec {
            TemplateValueTypeSpec::Type(ty)
                if let Some(cast) = registry.get_to_condition_fn(ty) =>
            {
                let out_property = self
                    .property
                    .map(move |repr| cast(repr).expect("valid type"));
                Ok(out_property.into_dyn())
            }
            _ => Err(self),
        }
    }

    fn try_into_integer(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, i64>, Self> {
        let Self { ty_spec, property } = self;
        try_unwrap_value_property::<i64>(&ty_spec, property, registry)
            .map_err(|property| Self { ty_spec, property })
    }

    fn try_into_timestamp(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, Timestamp>, Self> {
        let Self { ty_spec, property } = self;
        try_unwrap_value_property::<Timestamp>(&ty_spec, property, registry)
            .map_err(|property| Self { ty_spec, property })
    }

    fn try_into_serialize(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<BoxedSerializeProperty<'a>> {
        let serialize = try_make_value_serialize_fn(&self.ty_spec, registry)?;
        Some(self.property.map(serialize).into_dyn())
    }

    fn try_into_template(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<Box<dyn Template + 'a>> {
        let format = try_make_value_template_fn(&self.ty_spec, registry)?;
        Some(self.property.map(format).into_template())
    }

    fn try_into_eq(
        self,
        other: Self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, bool>> {
        match (self, other) {
            (
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(lty),
                    property: lhs,
                },
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(rty),
                    property: rhs,
                },
            ) if let Some(eq) = registry.get_eq_fn(&lty, &rty) => {
                let out_property = (lhs, rhs).map(move |(l, r)| eq(l, r).expect("valid type"));
                Some(out_property.into_dyn())
            }
            // Comparison between T and Option<U> doesn't fail, and returns
            // false if either side is None. This is more capable than comparing
            // Option<T> and Option<U> because PartialEq isn't implemented for
            // different types wrapped in Option.
            (
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(lty @ TemplateValueType::Scalar(_)),
                    property: lhs,
                },
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(TemplateValueType::Option(rid)),
                    property: rhs,
                },
            ) if let Some(eq) = registry.get_eq_fn(&lty, &TemplateValueType::Scalar(rid)) => {
                let out_property = (lhs, rhs).map(move |(l, r)| ignore_missing_value(eq(l, r)));
                Some(out_property.into_dyn())
            }
            (
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(TemplateValueType::Option(lid)),
                    property: lhs,
                },
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(rty @ TemplateValueType::Scalar(_)),
                    property: rhs,
                },
            ) if let Some(eq) = registry.get_eq_fn(&TemplateValueType::Scalar(lid), &rty) => {
                let out_property = (lhs, rhs).map(move |(l, r)| ignore_missing_value(eq(l, r)));
                Some(out_property.into_dyn())
            }
            _ => None,
        }
    }

    fn try_into_cmp(
        self,
        other: Self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, Ordering>> {
        match (self, other) {
            (
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(lty),
                    property: lhs,
                },
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(rty),
                    property: rhs,
                },
            ) if let Some(cmp) = registry.get_cmp_fn(&lty, &rty) => {
                let out_property = (lhs, rhs).map(move |(l, r)| cmp(l, r).expect("valid type"));
                Some(out_property.into_dyn())
            }
            // To compare T and Option<U>, T is wrapped in Option. This is fine
            // for now since we only support total ordering.
            (
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(TemplateValueType::Scalar(lid)),
                    property: lhs,
                },
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(rty @ TemplateValueType::Option(_)),
                    property: rhs,
                },
            ) if let Some(cmp) = registry.get_cmp_fn(&TemplateValueType::Option(lid), &rty) => {
                let out_property = (lhs, rhs).map(move |(l, r)| cmp(l, r).expect("valid type"));
                Some(out_property.into_dyn())
            }
            (
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(lty @ TemplateValueType::Option(_)),
                    property: lhs,
                },
                Self {
                    ty_spec: TemplateValueTypeSpec::Type(TemplateValueType::Scalar(rid)),
                    property: rhs,
                },
            ) if let Some(cmp) = registry.get_cmp_fn(&lty, &TemplateValueType::Option(rid)) => {
                let out_property = (lhs, rhs).map(move |(l, r)| cmp(l, r).expect("valid type"));
                Some(out_property.into_dyn())
            }
            _ => None,
        }
    }
}

pub enum TemplatePropertyKind<'a> {
    Value(ValueProperty<'a>),

    // Both TemplateProperty and Template can represent a value to be evaluated
    // dynamically, which suggests that `Box<dyn Template + 'a>` could be
    // composed as `Box<dyn TemplateProperty<Output = Box<dyn Template ..`.
    // However, there's a subtle difference: TemplateProperty is strict on
    // error, whereas Template is usually lax and prints an error inline. If
    // `concat(x, y)` were a property returning Template, and if `y` failed to
    // evaluate, the whole expression would fail. In this example, a partial
    // evaluation output is more useful. That's one reason why Template isn't
    // wrapped in a TemplateProperty. Another reason is that the outermost
    // caller expects a Template, not a TemplateProperty of Template output.
    Template(Box<dyn Template + 'a>),
    ListTemplate(Box<dyn ListTemplate + 'a>),
}

impl<'a> TemplatePropertyKind<'a> {
    pub fn wrap_property<O: TemplateValue>(
        property: impl TemplateProperty<Output = O> + 'a,
    ) -> Self {
        Self::Value(ValueProperty::new(property))
    }

    pub fn wrap_template(template: Box<dyn Template + 'a>) -> Self {
        Self::Template(template)
    }

    /// Type name of the property output.
    pub fn type_name(&self, registry: &TemplateTypeRegistry) -> &'static str {
        match self {
            Self::Value(value) => value_type_name(&value.ty_spec, registry),
            Self::Template(_) => "Template",
            // The type name isn't changed to "ListTemplate" because List.map()
            // can return either List<T> or ListTemplate, so it is still
            // documented as returning "AnyList".
            Self::ListTemplate(_) => "AnyList",
        }
    }

    /// Extracts property of `ByteString` type or newtype.
    fn try_into_byte_string(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, BString>, Self> {
        match self {
            Self::Value(value) => value.try_into_byte_string(registry).map_err(Self::Value),
            _ => Err(self),
        }
    }

    /// Extracts property of `String` type or newtype.
    fn try_into_string(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, String>, Self> {
        match self {
            Self::Value(value) => value.try_into_string(registry).map_err(Self::Value),
            _ => Err(self),
        }
    }

    fn try_into_boolean(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Result<BoxedTemplateProperty<'a, bool>, Self> {
        match self {
            Self::Value(value) => value.try_into_boolean(registry).map_err(Self::Value),
            // Template types could also be evaluated to boolean, but it's less
            // likely to apply label() or .map() and use the result as
            // conditional.
            Self::Template(_) => Err(self),
            Self::ListTemplate(_) => Err(self),
        }
    }

    fn try_into_integer(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, i64>, Self> {
        match self {
            Self::Value(value) => value.try_into_integer(registry).map_err(Self::Value),
            _ => Err(self),
        }
    }

    fn try_into_timestamp(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Result<BoxedTemplateProperty<'a, Timestamp>, Self> {
        match self {
            Self::Value(value) => value.try_into_timestamp(registry).map_err(Self::Value),
            _ => Err(self),
        }
    }

    fn try_into_serialize(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<BoxedSerializeProperty<'a>> {
        match self {
            Self::Value(value) => value.try_into_serialize(registry),
            Self::Template(_) => None,
            Self::ListTemplate(_) => None,
        }
    }

    fn try_into_template(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<Box<dyn Template + 'a>> {
        match self {
            Self::Value(value) => value.try_into_template(registry),
            Self::Template(template) => Some(template),
            Self::ListTemplate(template) => Some(template),
        }
    }

    fn try_into_eq(
        self,
        other: Self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, bool>> {
        match (self, other) {
            (Self::Value(lhs), Self::Value(rhs)) => lhs.try_into_eq(rhs, registry),
            (Self::Value(_), _) => None,
            (Self::Template(_), _) => None,
            (Self::ListTemplate(_), _) => None,
        }
    }

    fn try_into_cmp(
        self,
        other: Self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, Ordering>> {
        match (self, other) {
            (Self::Value(lhs), Self::Value(rhs)) => lhs.try_into_cmp(rhs, registry),
            (Self::Value(_), _) => None,
            (Self::Template(_), _) => None,
            (Self::ListTemplate(_), _) => None,
        }
    }
}

/// Creates the registry of types available to a template language.
pub fn new_core_type_registry() -> TemplateTypeRegistry {
    let mut registry = TemplateTypeRegistry::empty();
    registry
        .register::<BString>("ByteString")
        .conditionable()
        .formattable()
        .serializable()
        .equatable();
    registry
        .register::<Vec<BString>>("List<ByteString>")
        .conditionable()
        .formattable()
        .serializable();
    registry
        .register::<String>("String")
        .conditionable()
        .formattable()
        .serializable()
        .equatable()
        .equatable_with::<BString>();
    registry
        .register::<Vec<String>>("List<String>")
        .conditionable()
        .formattable()
        .serializable();
    registry
        .register::<bool>("Boolean")
        .conditionable()
        .formattable()
        .serializable()
        .equatable();
    registry
        .register::<i64>("Integer")
        .formattable()
        .serializable()
        .equatable()
        .comparable();
    registry
        .register::<Option<i64>>("Option<Integer>")
        .conditionable()
        .formattable()
        .serializable()
        .equatable()
        .comparable();
    registry
        .register::<ConfigValueWrapper>("ConfigValue")
        .formattable()
        .serializable();
    registry
        .register::<Option<ConfigValueWrapper>>("Option<ConfigValue>")
        .conditionable()
        .formattable()
        .serializable();
    registry
        .register::<PathBuf>("FsPath")
        .formattable()
        .serializable();
    registry
        .register::<Option<PathBuf>>("Option<FsPath>")
        .conditionable()
        .formattable()
        .serializable();
    registry
        .register::<Signature>("Signature")
        .formattable()
        .serializable();
    registry
        .register::<Email>("Email")
        .conditionable()
        .formattable()
        .serializable()
        .equatable()
        .equatable_with::<String>();
    registry.register::<SizeHint>("SizeHint").serializable();
    registry.register::<RegexCaptures>("RegexCaptures");
    registry
        .register::<Timestamp>("Timestamp")
        .formattable()
        .serializable();
    registry
        .register::<TimestampRange>("TimestampRange")
        .formattable()
        .serializable();
    registry
}

fn register_symbols<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    register_functions(table);
    register_byte_string_methods(table);
    register_formattable_list_methods::<_, BString>(table);
    register_string_methods(table);
    register_formattable_list_methods::<_, String>(table);
    table.register_methods::<bool>();
    table.register_methods::<i64>();
    register_config_value_methods(table);
    register_fs_path_methods(table);
    register_signature_methods(table);
    register_email_methods(table);
    register_size_hint_methods(table);
    register_regex_captures_methods(table);
    register_timestamp_methods(table);
    register_timestamp_range_methods(table);
    register_value_list_methods(table);
}

/// Function that translates global function call node.
// The lifetime parameter 'a could be replaced with for<'a> to keep the method
// table away from a certain lifetime. That's technically more correct, but I
// couldn't find an easy way to expand that to the core template methods, which
// are defined for L: TemplateLanguage<'a>. That's why the build fn table is
// bound to a named lifetime, and therefore can't be cached statically.
type BuildFunctionFn<'a, L> = dyn Fn(
    &L,
    &mut TemplateDiagnostics,
    &BuildContext<'a, '_>,
    &FunctionCallNode,
) -> TemplateParseResult<TemplatePropertyKind<'a>>;

type BuildMethodFn<'a, L, T> = fn(
    &L,
    &mut TemplateDiagnostics,
    &BuildContext<'a, '_>,
    T,
    &FunctionCallNode,
) -> TemplateParseResult<TemplatePropertyKind<'a>>;

/// Function that translates method call node of `ListTemplate`.
type BuildListTemplateMethodFn<'a, L> = BuildMethodFn<'a, L, Box<dyn ListTemplate + 'a>>;

/// Table of functions that translate global function call node.
type BuildFunctionFnMap<'a, L> = HashMap<&'static str, Box<BuildFunctionFn<'a, L>>>;

/// Translates a method call node on a type-erased value type.
trait BuildValueMethod<'a, L: ?Sized> {
    fn build(
        &self,
        language: &L,
        diagnostics: &mut TemplateDiagnostics,
        build_ctx: &BuildContext<'a, '_>,
        self_property: BoxedTemplateProperty<'a, TemplateValueRepr>,
        function: &FunctionCallNode,
    ) -> TemplateParseResult<TemplatePropertyKind<'a>>;
}

/// Table of functions that translate method call node of type-erased value types.
type BuildValueMethodMap<'a, L> = HashMap<&'static str, Box<dyn BuildValueMethod<'a, L>>>;

/// Translates a method call node on `T`.
///
/// If `F` is a zero-sized type, this wrapper is also ZST and can be boxed
/// without heap allocation.
struct TypedValueMethod<T, F> {
    build_fn: F,
    signature: PhantomData<fn(T)>,
}

impl<'a, L, T, F> BuildValueMethod<'a, L> for TypedValueMethod<T, F>
where
    L: TemplateLanguage<'a> + ?Sized,
    T: TemplateValue,
    F: Fn(
        &L,
        &mut TemplateDiagnostics,
        &BuildContext<'a, '_>,
        BoxedTemplateProperty<'a, T>,
        &FunctionCallNode,
    ) -> TemplateParseResult<TemplatePropertyKind<'a>>,
{
    fn build(
        &self,
        language: &L,
        diagnostics: &mut TemplateDiagnostics,
        build_ctx: &BuildContext<'a, '_>,
        self_property: BoxedTemplateProperty<'a, TemplateValueRepr>,
        function: &FunctionCallNode,
    ) -> TemplateParseResult<TemplatePropertyKind<'a>> {
        // Boxing here because the converted self_property type can't be named
        let self_property =
            cast_value_property::<T>(self_property, language.type_registry()).into_dyn();
        (self.build_fn)(language, diagnostics, build_ctx, self_property, function)
    }
}

/// Translates a method call node on dynamic `List<T>`.
type BuildValueListMethodFn<'a, L> = fn(
    &L,
    &mut TemplateDiagnostics,
    &BuildContext<'a, '_>,
    &TemplateValueTypeSpec,
    BoxedTemplateProperty<'a, TemplateValueRepr>,
    &FunctionCallNode,
) -> TemplateParseResult<TemplatePropertyKind<'a>>;

/// Table of functions that translate method call node of dynamic `List<T>`.
type BuildValueListMethodFnMap<'a, L> = HashMap<&'static str, BuildValueListMethodFn<'a, L>>;

/// Table of functions that translate method call node of `ListTemplate`.
type BuildListTemplateMethodFnMap<'a, L> = HashMap<&'static str, BuildListTemplateMethodFn<'a, L>>;

/// Symbol table of functions and methods.
pub struct TemplateSymbolTable<'a, L: ?Sized> {
    functions: BuildFunctionFnMap<'a, L>,
    methods: HashMap<TemplateValueType, BuildValueMethodMap<'a, L>>,
    value_list_methods: BuildValueListMethodFnMap<'a, L>,
    list_template_methods: BuildListTemplateMethodFnMap<'a, L>,
}

fn value_type_name(
    ty_spec: &TemplateValueTypeSpec,
    registry: &TemplateTypeRegistry,
) -> &'static str {
    match ty_spec {
        TemplateValueTypeSpec::Type(ty) => match ty {
            TemplateValueType::Scalar(_) | TemplateValueType::Option(_) => {
                registry.get_type_name(ty).expect("registered type")
            }
            TemplateValueType::List(_) => "AnyList", // TODO: "List<{item_ty_spec}>"
        },
        TemplateValueTypeSpec::Any(_) => "Any",
    }
}

/// Converts a type-erased property back to the concrete type.
fn cast_value_property<'a, T: TemplateValue>(
    property: BoxedTemplateProperty<'a, TemplateValueRepr>,
    registry: &TemplateTypeRegistry,
) -> impl TemplateProperty<Output = T> + use<'a, T> {
    let ty = T::value_type();
    let type_name = registry.get_type_name(&ty).expect("registered type");
    property.and_then(move |repr| reject_missing_value(T::try_from_repr(repr), type_name))
}

/// Coerces a type-erased property of type `ty` to `T` if its inner type
/// matches.
fn try_unwrap_value_property<'a, T: TemplateValue>(
    ty_spec: &TemplateValueTypeSpec,
    property: BoxedTemplateProperty<'a, TemplateValueRepr>,
    registry: &TemplateTypeRegistry,
) -> Result<BoxedTemplateProperty<'a, T>, BoxedTemplateProperty<'a, TemplateValueRepr>> {
    try_unwrap_value_property_with(ty_spec, property, registry, reject_missing_value)
}

/// Coerces a type-erased property of type `ty` to `T` if its inner type
/// matches, falling back to a default value if the value is missing.
///
/// For example, a `None` value of a string newtype can be converted to `""`.
fn try_unwrap_value_property_or_default<'a, T: Default + TemplateValue>(
    ty_spec: &TemplateValueTypeSpec,
    property: BoxedTemplateProperty<'a, TemplateValueRepr>,
    registry: &TemplateTypeRegistry,
) -> Result<BoxedTemplateProperty<'a, T>, BoxedTemplateProperty<'a, TemplateValueRepr>> {
    try_unwrap_value_property_with(ty_spec, property, registry, |r, _| {
        Ok(ignore_missing_value(r))
    })
}

fn try_unwrap_value_property_with<'a, T, F>(
    ty_spec: &TemplateValueTypeSpec,
    property: BoxedTemplateProperty<'a, TemplateValueRepr>,
    registry: &TemplateTypeRegistry,
    process: F,
) -> Result<BoxedTemplateProperty<'a, T>, BoxedTemplateProperty<'a, TemplateValueRepr>>
where
    T: TemplateValue,
    F: Fn(Result<T, TemplateValueExtractionError>, &str) -> Result<T, TemplatePropertyError> + 'a,
{
    let ty = match ty_spec {
        TemplateValueTypeSpec::Type(ty) => ty,
        TemplateValueTypeSpec::Any(_) => return Err(property),
    };
    let unwrapped_ty = match ty {
        TemplateValueType::Scalar(_) => ty,
        TemplateValueType::Option(id) => &TemplateValueType::Scalar(*id),
        TemplateValueType::List(_) => return Err(property),
    };
    let type_name = registry
        .get_type_name(unwrapped_ty)
        .expect("registered type");
    if *unwrapped_ty == T::value_type() {
        let inner_property =
            property.and_then(move |repr| process(T::try_from_repr(repr), type_name));
        Ok(inner_property.into_dyn())
    } else if let Some((inner_ty, cast)) = registry.get_newtype(unwrapped_ty)
        && *inner_ty == T::value_type()
    {
        let inner_property = property
            .and_then(move |repr| process(cast(repr).and_then(T::try_from_repr), type_name));
        Ok(inner_property.into_dyn())
    } else {
        Err(property)
    }
}

fn reject_missing_value<T>(
    result: Result<T, TemplateValueExtractionError>,
    type_name: &str,
) -> Result<T, TemplatePropertyError> {
    result.map_err(|err| match err {
        TemplateValueExtractionError::UnexpectedType(ty) => panic!("unexpected type: {ty:?}"),
        TemplateValueExtractionError::MissingValue => {
            TemplatePropertyError(format!("No value set to Option<{type_name}>").into())
        }
    })
}

fn ignore_missing_value<T: Default>(result: Result<T, TemplateValueExtractionError>) -> T {
    result.unwrap_or_else(|err| match err {
        TemplateValueExtractionError::UnexpectedType(ty) => {
            panic!("unexpected type: {ty:?}")
        }
        TemplateValueExtractionError::MissingValue => T::default(),
    })
}

type ValueSerializeFn = dyn Fn(TemplateValueRepr) -> Box<dyn erased_serde::Serialize>;
type ValueTemplateFn = dyn Fn(TemplateValueRepr) -> Box<dyn Template>;

fn try_make_value_serialize_fn(
    ty_spec: &TemplateValueTypeSpec,
    registry: &Rc<TemplateTypeRegistry>,
) -> Option<Box<ValueSerializeFn>> {
    fn serialize_list(
        repr: TemplateValueRepr,
        serialize_item: &ValueSerializeFn,
    ) -> Box<dyn erased_serde::Serialize> {
        let list = TemplateValueList::try_from_repr(repr).expect("list type");
        Box::new(list.items.into_iter().map(serialize_item).collect_vec())
    }
    match ty_spec {
        TemplateValueTypeSpec::Type(ty) => match ty {
            TemplateValueType::Scalar(_) | TemplateValueType::Option(_) => {
                let cast = registry.get_to_serialize_fn(ty)?;
                Some(Box::new(move |repr| cast(repr).expect("valid type")))
            }
            TemplateValueType::List(item_ty_spec) => {
                let serialize_item = try_make_value_serialize_fn(item_ty_spec, registry)?;
                Some(Box::new(move |repr| serialize_list(repr, &serialize_item)))
            }
        },
        TemplateValueTypeSpec::Any(ops) if ops.serialize => {
            let registry = registry.clone();
            Some(Box::new(move |repr| {
                let ty = repr.actual_value_type();
                match &ty {
                    TemplateValueType::Scalar(_) | TemplateValueType::Option(_) => {
                        let cast =
                            try_this_or_scalar_ty(&ty, |ty| registry.get_to_serialize_fn(ty))
                                .expect("supported type");
                        cast(repr).expect("valid type")
                    }
                    TemplateValueType::List(item_ty_spec) => {
                        let serialize_item = try_make_value_serialize_fn(item_ty_spec, &registry)
                            .expect("supported type");
                        serialize_list(repr, &serialize_item)
                    }
                }
            }))
        }
        TemplateValueTypeSpec::Any(_) => None,
    }
}

fn try_make_value_template_fn(
    ty_spec: &TemplateValueTypeSpec,
    registry: &Rc<TemplateTypeRegistry>,
) -> Option<Box<ValueTemplateFn>> {
    fn format_list(repr: TemplateValueRepr, format_item: &ValueTemplateFn) -> Box<dyn Template> {
        let list = TemplateValueList::try_from_repr(repr).expect("list type");
        let contents = list.items.into_iter().map(format_item).collect();
        Box::new(JoinTemplate::new(Literal(" "), contents))
    }
    fn maybe_labeled(template: Box<dyn Template>, labels: Vec<String>) -> Box<dyn Template> {
        match &labels[..] {
            &[] => template,
            _ => Box::new(LabelTemplate::new(template, Literal(labels))),
        }
    }
    match ty_spec {
        TemplateValueTypeSpec::Type(ty) => match ty {
            TemplateValueType::Scalar(_) | TemplateValueType::Option(_) => {
                let cast = registry.get_to_template_fn(ty)?;
                Some(Box::new(move |repr| {
                    let labeled = repr.flatten_labels();
                    maybe_labeled(cast(labeled.repr).expect("valid type"), labeled.labels)
                }))
            }
            TemplateValueType::List(item_ty_spec) => {
                let format_item = try_make_value_template_fn(item_ty_spec, registry)?;
                Some(Box::new(move |repr| {
                    let labeled = repr.flatten_labels();
                    maybe_labeled(format_list(labeled.repr, &format_item), labeled.labels)
                }))
            }
        },
        TemplateValueTypeSpec::Any(ops) if ops.template => {
            let registry = registry.clone();
            Some(Box::new(move |repr| {
                let labeled = repr.flatten_labels();
                let ty = labeled.repr.actual_value_type();
                let template = match &ty {
                    TemplateValueType::Scalar(_) | TemplateValueType::Option(_) => {
                        let cast = try_this_or_scalar_ty(&ty, |ty| registry.get_to_template_fn(ty))
                            .expect("supported type");
                        cast(labeled.repr).expect("valid type")
                    }
                    TemplateValueType::List(item_ty_spec) => {
                        let format_item = try_make_value_template_fn(item_ty_spec, &registry)
                            .expect("supported type");
                        format_list(labeled.repr, &format_item)
                    }
                };
                maybe_labeled(template, labeled.labels)
            }))
        }
        TemplateValueTypeSpec::Any(_) => None,
    }
}

/// Looks up an operation for the runtime type, falling back to the scalar type.
///
/// See [`TemplateValueRepr::actual_value_type()`] for why a scalar value can
/// have an optional runtime type.
fn try_this_or_scalar_ty<T>(
    ty: &TemplateValueType,
    f: impl Fn(&TemplateValueType) -> Option<T>,
) -> Option<T> {
    f(ty).or_else(|| match ty {
        TemplateValueType::Scalar(_) => None,
        TemplateValueType::Option(id) => f(&TemplateValueType::Scalar(*id)),
        TemplateValueType::List(_) => None,
    })
}

impl<L: ?Sized> TemplateSymbolTable<'_, L> {
    pub fn empty() -> Self {
        Self {
            functions: HashMap::new(),
            methods: HashMap::new(),
            value_list_methods: HashMap::new(),
            list_template_methods: HashMap::new(),
        }
    }
}

impl<'a, L> TemplateSymbolTable<'a, L>
where
    L: TemplateLanguage<'a> + ?Sized,
{
    /// Creates new symbol table containing the builtin functions and methods.
    pub fn builtin() -> Self {
        let mut table = Self {
            functions: HashMap::new(),
            methods: HashMap::new(),
            value_list_methods: HashMap::new(),
            list_template_methods: builtin_list_template_methods(),
        };
        register_symbols(&mut table);
        table
    }

    /// Registers global functions.
    pub fn register_functions(&mut self) -> TemplateFunctionTableRegistration<'a, '_, L> {
        TemplateFunctionTableRegistration {
            map: &mut self.functions,
        }
    }

    /// Registers methods on `T`. Inserts a new empty method table as needed.
    ///
    /// Since optional values are implicitly unwrapped, the receiver type must
    /// not be `Option`.
    #[track_caller]
    pub fn register_methods<T: TemplateValue>(
        &mut self,
    ) -> TemplateMethodTableRegistration<'a, '_, L, T> {
        let ty = T::value_type();
        assert_matches!(ty, TemplateValueType::Scalar(_));
        let map = self.methods.entry(ty).or_default();
        TemplateMethodTableRegistration {
            map,
            signature: PhantomData,
        }
    }

    /// Translates the function call node `function` by using this symbol table.
    pub fn build_function(
        &self,
        language: &L,
        diagnostics: &mut TemplateDiagnostics,
        build_ctx: &BuildContext<'a, '_>,
        function: &FunctionCallNode,
    ) -> TemplateParseResult<TemplatePropertyKind<'a>> {
        let table = &self.functions;
        let build = template_parser::lookup_function(table, function)?;
        build(language, diagnostics, build_ctx, function)
    }

    /// Applies the method call node `function` to the given `property` by using
    /// this symbol table.
    pub fn build_method(
        &self,
        language: &L,
        diagnostics: &mut TemplateDiagnostics,
        build_ctx: &BuildContext<'a, '_>,
        property: TemplatePropertyKind<'a>,
        function: &FunctionCallNode,
    ) -> TemplateParseResult<TemplatePropertyKind<'a>> {
        let type_name = property.type_name(language.type_registry());
        let no_method_err = || {
            TemplateParseError::with_span(
                TemplateParseErrorKind::NoSuchMethod {
                    type_name: type_name.to_owned(),
                    name: function.name.to_owned(),
                    candidates: vec![],
                },
                function.name_span,
            )
        };
        match property {
            TemplatePropertyKind::Value(ValueProperty {
                ty_spec: TemplateValueTypeSpec::Type(ty),
                property,
            }) => self.build_value_method(language, diagnostics, build_ctx, ty, property, function),
            TemplatePropertyKind::Value(ValueProperty {
                ty_spec: TemplateValueTypeSpec::Any(_),
                ..
            }) => Err(no_method_err()),
            TemplatePropertyKind::Template(_) => Err(no_method_err()),
            TemplatePropertyKind::ListTemplate(template) => {
                let table = &self.list_template_methods;
                let build = template_parser::lookup_method(type_name, table, function)?;
                build(language, diagnostics, build_ctx, template, function)
            }
        }
    }

    fn build_value_method(
        &self,
        language: &L,
        diagnostics: &mut TemplateDiagnostics,
        build_ctx: &BuildContext<'a, '_>,
        ty: TemplateValueType,
        property: BoxedTemplateProperty<'a, TemplateValueRepr>,
        function: &FunctionCallNode,
    ) -> TemplateParseResult<TemplatePropertyKind<'a>> {
        let registry = language.type_registry();
        let unwrapped_ty = match ty {
            TemplateValueType::Scalar(_) => ty,
            TemplateValueType::Option(id) => TemplateValueType::Scalar(id),
            TemplateValueType::List(spec) => {
                let type_name = "AnyList"; // TODO: "List<{spec}>"
                let table = &self.value_list_methods;
                let build = template_parser::lookup_method(type_name, table, function)?;
                return build(language, diagnostics, build_ctx, &spec, property, function);
            }
        };
        let type_name = registry
            .get_type_name(&unwrapped_ty)
            .expect("registered type");
        if let Some(table) = self.methods.get(&unwrapped_ty) {
            let method = template_parser::lookup_method(type_name, table, function)?;
            method.build(language, diagnostics, build_ctx, property, function)
        } else if let Some((inner_ty, cast)) = registry.get_newtype(&unwrapped_ty)
            && let Some(table) = self.methods.get(inner_ty)
        {
            // Use the original type name for error
            let method = template_parser::lookup_method(type_name, table, function)?;
            let inner_property = property
                .and_then(move |repr| reject_missing_value(cast(repr), type_name))
                .into_dyn();
            method.build(language, diagnostics, build_ctx, inner_property, function)
        } else {
            panic!("no method table registered for type: {unwrapped_ty:?}");
        }
    }
}

/// Registers global functions.
pub struct TemplateFunctionTableRegistration<'a, 'b, L: ?Sized> {
    map: &'b mut BuildFunctionFnMap<'a, L>,
}

impl<'a, L> TemplateFunctionTableRegistration<'a, '_, L>
where
    L: TemplateLanguage<'a> + ?Sized,
{
    /// Registers a new global function builder.
    #[track_caller]
    pub fn insert<F>(&mut self, name: &'static str, build_fn: F)
    where
        F: Fn(
            &L,
            &mut TemplateDiagnostics,
            &BuildContext<'a, '_>,
            &FunctionCallNode,
        ) -> TemplateParseResult<TemplatePropertyKind<'a>>,
        F: 'static,
    {
        let old = self.map.insert(name, Box::new(build_fn));
        assert!(old.is_none(), "function already registered: {name}");
    }
}

/// Registers methods on `T`.
pub struct TemplateMethodTableRegistration<'a, 'b, L: ?Sized, T> {
    map: &'b mut BuildValueMethodMap<'a, L>,
    signature: PhantomData<fn(T)>,
}

impl<'a, L, T> TemplateMethodTableRegistration<'a, '_, L, T>
where
    L: TemplateLanguage<'a> + ?Sized,
    T: TemplateValue,
{
    /// Registers a new method builder.
    #[track_caller]
    pub fn insert<F>(&mut self, name: &'static str, build_fn: F)
    where
        F: Fn(
            &L,
            &mut TemplateDiagnostics,
            &BuildContext<'a, '_>,
            BoxedTemplateProperty<'a, T>,
            &FunctionCallNode,
        ) -> TemplateParseResult<TemplatePropertyKind<'a>>,
        F: 'static,
    {
        let wrapper = TypedValueMethod {
            build_fn,
            signature: PhantomData,
        };
        let old = self.map.insert(name, Box::new(wrapper));
        assert!(old.is_none(), "method already registered: {name}");
    }
}

/// Opaque struct that represents a template value.
pub struct Expression<'a> {
    property: TemplatePropertyKind<'a>,
    labels: Vec<String>,
}

impl<'a> Expression<'a> {
    fn unlabeled(property: TemplatePropertyKind<'a>) -> Self {
        let labels = vec![];
        Self { property, labels }
    }

    fn with_label(property: TemplatePropertyKind<'a>, label: impl Into<String>) -> Self {
        let labels = vec![label.into()];
        Self { property, labels }
    }
}

impl<'a> Expression<'a> {
    pub fn type_name(&self, registry: &TemplateTypeRegistry) -> &'static str {
        self.property.type_name(registry)
    }

    // TODO: rename try_into_boolean() because it isn't a pure extraction fn?
    pub fn try_into_boolean(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<BoxedTemplateProperty<'a, bool>> {
        self.property.try_into_boolean(registry).ok()
    }

    pub fn try_into_integer(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, i64>> {
        self.property.try_into_integer(registry).ok()
    }

    pub fn try_into_timestamp(
        self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, Timestamp>> {
        self.property.try_into_timestamp(registry).ok()
    }

    /// Transforms into a byte string property by formatting the value if
    /// needed.
    pub fn try_into_byte_stringify(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<BoxedTemplateProperty<'a, BString>> {
        let property = match self.property.try_into_byte_string(registry) {
            Ok(bytes_property) => return Some(bytes_property),
            Err(property) => property,
        };
        let property = match property.try_into_string(registry) {
            Ok(string_property) => return Some(string_property.map(BString::from).into_dyn()),
            Err(property) => property,
        };
        let template = property.try_into_template(registry)?;
        Some(PlainTextFormattedProperty::new(template).into_dyn())
    }

    /// Transforms into a string property by formatting the value if needed.
    pub fn try_into_stringify(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<BoxedTemplateProperty<'a, String>> {
        let from_bytes =
            |s: BString| Ok(String::from_utf8(s.into()).map_err(|err| err.utf8_error())?);
        let property = match self.property.try_into_string(registry) {
            Ok(string_property) => return Some(string_property),
            Err(property) => property,
        };
        let property = match property.try_into_byte_string(registry) {
            Ok(bytes_property) => return Some(bytes_property.and_then(from_bytes).into_dyn()),
            Err(property) => property,
        };
        let template = property.try_into_template(registry)?;
        Some(
            PlainTextFormattedProperty::new(template)
                .and_then(from_bytes)
                .into_dyn(),
        )
    }

    fn into_value_wrapper(self) -> MaybeLegacyExpression<'a> {
        match self.property {
            TemplatePropertyKind::Value(value) if self.labels.is_empty() => {
                MaybeLegacy::Value(value)
            }
            TemplatePropertyKind::Value(ValueProperty { ty_spec, property }) => {
                let labels = self.labels;
                let property = property
                    .map(move |repr| repr.labeled(labels.clone()))
                    .into_dyn();
                MaybeLegacy::Value(ValueProperty { ty_spec, property })
            }
            _ => MaybeLegacy::Legacy(self),
        }
    }

    pub fn try_into_serialize(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<BoxedSerializeProperty<'a>> {
        self.property.try_into_serialize(registry)
    }

    pub fn try_into_template(
        self,
        registry: &Rc<TemplateTypeRegistry>,
    ) -> Option<Box<dyn Template + 'a>> {
        let template = self.property.try_into_template(registry)?;
        if self.labels.is_empty() {
            Some(template)
        } else {
            Some(Box::new(LabelTemplate::new(template, Literal(self.labels))))
        }
    }

    /// Transforms into a property that will evaluate to `self == other`.
    pub fn try_into_eq(
        self,
        other: Self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, bool>> {
        self.property.try_into_eq(other.property, registry)
    }

    pub fn try_into_cmp(
        self,
        other: Self,
        registry: &TemplateTypeRegistry,
    ) -> Option<BoxedTemplateProperty<'a, Ordering>> {
        self.property.try_into_cmp(other.property, registry)
    }
}

/// Represents either a value property or a legacy opaque object.
enum MaybeLegacy<V, L> {
    /// `TemplateProperty<'a, Output = T<'static>>`
    Value(V),
    /// `T<'a>`
    Legacy(L),
}

type MaybeLegacyExpression<'a> = MaybeLegacy<ValueProperty<'a>, Expression<'a>>;
type MaybeLegacyExpressionVec<'a> = MaybeLegacy<Vec<ValueProperty<'a>>, Vec<Expression<'a>>>;

impl<'a> MaybeLegacyExpression<'a> {
    fn into_legacy(self) -> Expression<'a> {
        match self {
            Self::Value(value) => {
                let property = TemplatePropertyKind::Value(value);
                Expression::unlabeled(property)
            }
            Self::Legacy(expression) => expression,
        }
    }
}

impl<'a> FromIterator<MaybeLegacyExpression<'a>> for MaybeLegacyExpressionVec<'a> {
    fn from_iter<I: IntoIterator<Item = MaybeLegacyExpression<'a>>>(iter: I) -> Self {
        collect_maybe_legacy(iter, MaybeLegacyExpression::into_legacy)
    }
}

fn collect_maybe_legacy<V, L>(
    iter: impl IntoIterator<Item = MaybeLegacy<V, L>>,
    into_legacy: impl FnMut(MaybeLegacy<V, L>) -> L,
) -> MaybeLegacy<Vec<V>, Vec<L>> {
    let mut values = Vec::new();
    let mut iter = iter.into_iter();
    while let Some(item) = iter.next() {
        match item {
            MaybeLegacy::Value(v) => values.push(v),
            MaybeLegacy::Legacy(_) => {
                let objects =
                    itertools::chain!(values.into_iter().map(MaybeLegacy::Value), [item], iter)
                        .map(into_legacy)
                        .collect();
                return MaybeLegacy::Legacy(objects);
            }
        }
    }
    MaybeLegacy::Value(values)
}

/// Environment (locals and self) in a stack frame.
#[derive(Clone)]
pub struct BuildContext<'a, 'i> {
    /// Map of functions to create `Expression` in the current scope.
    local_variables: HashMap<&'i str, &'i dyn Fn() -> Expression<'a>>,
    /// Stack of `local_variables` from enclosing alias call sites. This ensures
    /// that variables from outer scopes do not leak into nested expansions, and
    /// caller scopes can be restored when evaluating the alias parameters.
    caller_locals: Vec<HashMap<&'i str, &'i dyn Fn() -> Expression<'a>>>,
    /// Function to create a `self` property.
    ///
    /// This could be `local_variables["self"]`, but keyword lookup shouldn't be
    /// overridden by a user-defined `self` variable.
    self_variable: &'i dyn Fn() -> TemplatePropertyKind<'a>,
}

impl<'a, 'i> BuildContext<'a, 'i> {
    fn enter_alias(&mut self) {
        // Save the current `local_variables` to the caller stack and clear it
        // for the alias body so caller locals do not leak into the alias.
        let prev = std::mem::take(&mut self.local_variables);
        self.caller_locals.push(prev);
    }

    fn enter_parameter(&mut self) {
        // Restore the caller's scope for parameter substitution, discarding any
        // locals introduced inside the alias body.
        self.local_variables = self
            .caller_locals
            .pop()
            // If `caller_locals` is empty, then an alias wasn't entered, so
            // where did this parameter come from?
            .expect("alias parameter should only occur inside an alias");
    }

    fn has_outer_local(&self, name: &str) -> bool {
        self.caller_locals
            .iter()
            .any(|locals| locals.contains_key(name))
    }
}

/// Unwraps `AliasExpanded` nodes while updating `build_ctx` for alias and
/// parameter boundaries.
///
/// Use this instead of `template_parser::catch_aliases` whenever the closure
/// builds expressions with `build_ctx` so that local variable scoping rules are
/// maintained.
fn catch_aliases_with_ctx<'a, 'b, 'c, 'i, T>(
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, 'b>,
    node: &'c ExpressionNode<'i>,
    f: impl FnOnce(
        &mut TemplateDiagnostics,
        &BuildContext<'a, 'b>,
        &'c ExpressionNode<'i>,
    ) -> TemplateParseResult<T>,
) -> TemplateParseResult<T> {
    if !matches!(node.kind, ExpressionKind::AliasExpanded(..)) {
        return f(diagnostics, build_ctx, node);
    }
    let mut inner_build_ctx = build_ctx.clone();
    let mut cur = node;
    while let ExpressionKind::AliasExpanded(id, subst) = &cur.kind {
        match id {
            AliasId::Symbol(_) | AliasId::Pattern(..) | AliasId::Function(..) => {
                inner_build_ctx.enter_alias();
            }
            AliasId::Parameter(_) => {
                inner_build_ctx.enter_parameter();
            }
        }
        cur = subst;
    }
    // Pass the original `node` so diagnostics are attached to the full alias
    // expansion.
    template_parser::catch_aliases(diagnostics, node, |diagnostics, inner_node| {
        f(diagnostics, &inner_build_ctx, inner_node)
    })
}

fn build_keyword<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    name: &str,
    name_span: pest::Span<'_>,
) -> TemplateParseResult<TemplatePropertyKind<'a>> {
    // Keyword is a 0-ary method on the "self" property
    let table = language.symbol_table();
    let self_property = (build_ctx.self_variable)();
    let function = FunctionCallNode {
        name,
        name_span,
        args: vec![],
        keyword_args: vec![],
        args_span: name_span.end_pos().span(&name_span.end_pos()),
    };
    table
        .build_method(language, diagnostics, build_ctx, self_property, &function)
        .map_err(|err| match err.kind() {
            TemplateParseErrorKind::NoSuchMethod { candidates, .. } => {
                let kind = TemplateParseErrorKind::NoSuchKeyword {
                    name: name.to_owned(),
                    // TODO: filter methods by arity?
                    candidates: candidates.clone(),
                };
                TemplateParseError::with_span(kind, name_span)
            }
            // Since keyword is a 0-ary method, any argument errors mean there's
            // no such keyword.
            TemplateParseErrorKind::InvalidArguments { .. } => {
                let kind = TemplateParseErrorKind::NoSuchKeyword {
                    name: name.to_owned(),
                    // TODO: might be better to phrase the error differently
                    candidates: vec![format!("self.{name}(..)")],
                };
                TemplateParseError::with_span(kind, name_span)
            }
            // The keyword function may fail with the other reasons.
            _ => err,
        })
}

fn build_unary_operation<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    op: UnaryOp,
    arg_node: &ExpressionNode,
) -> TemplateParseResult<TemplatePropertyKind<'a>> {
    match op {
        UnaryOp::LogicalNot => {
            let arg = expect_boolean_expression(language, diagnostics, build_ctx, arg_node)?;
            Ok(arg.map(|v| !v).into_dyn_wrapped())
        }
        UnaryOp::Negate => {
            let arg = expect_integer_expression(language, diagnostics, build_ctx, arg_node)?;
            let out = arg.and_then(|v| {
                v.checked_neg()
                    .ok_or_else(|| TemplatePropertyError("Attempt to negate with overflow".into()))
            });
            Ok(out.into_dyn_wrapped())
        }
    }
}

fn build_binary_operation<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    op: BinaryOp,
    lhs_node: &ExpressionNode,
    rhs_node: &ExpressionNode,
    span: pest::Span<'_>,
) -> TemplateParseResult<TemplatePropertyKind<'a>> {
    type P<'a> = TemplatePropertyKind<'a>;
    match op {
        BinaryOp::LogicalOr => {
            let lhs = expect_boolean_expression(language, diagnostics, build_ctx, lhs_node)?;
            let rhs = expect_boolean_expression(language, diagnostics, build_ctx, rhs_node)?;
            let out = lhs.and_then(move |l| Ok(l || rhs.extract()?));
            Ok(out.into_dyn_wrapped())
        }
        BinaryOp::LogicalAnd => {
            let lhs = expect_boolean_expression(language, diagnostics, build_ctx, lhs_node)?;
            let rhs = expect_boolean_expression(language, diagnostics, build_ctx, rhs_node)?;
            let out = lhs.and_then(move |l| Ok(l && rhs.extract()?));
            Ok(out.into_dyn_wrapped())
        }
        BinaryOp::Eq | BinaryOp::Ne => {
            let lhs = build_expression(language, diagnostics, build_ctx, lhs_node)?;
            let rhs = build_expression(language, diagnostics, build_ctx, rhs_node)?;
            let lty = lhs.type_name(language.type_registry());
            let rty = rhs.type_name(language.type_registry());
            let eq = lhs
                .try_into_eq(rhs, language.type_registry())
                .ok_or_else(|| {
                    let message = format!("Cannot compare expressions of type `{lty}` and `{rty}`");
                    TemplateParseError::expression(message, span)
                })?;
            let out = match op {
                BinaryOp::Eq => eq.into_dyn(),
                BinaryOp::Ne => eq.map(|eq| !eq).into_dyn(),
                _ => unreachable!(),
            };
            Ok(P::wrap_property(out))
        }
        BinaryOp::Ge | BinaryOp::Gt | BinaryOp::Le | BinaryOp::Lt => {
            let lhs = build_expression(language, diagnostics, build_ctx, lhs_node)?;
            let rhs = build_expression(language, diagnostics, build_ctx, rhs_node)?;
            let lty = lhs.type_name(language.type_registry());
            let rty = rhs.type_name(language.type_registry());
            let cmp = lhs
                .try_into_cmp(rhs, language.type_registry())
                .ok_or_else(|| {
                    let message = format!("Cannot compare expressions of type `{lty}` and `{rty}`");
                    TemplateParseError::expression(message, span)
                })?;
            let out = match op {
                BinaryOp::Ge => cmp.map(|ordering| ordering.is_ge()).into_dyn(),
                BinaryOp::Gt => cmp.map(|ordering| ordering.is_gt()).into_dyn(),
                BinaryOp::Le => cmp.map(|ordering| ordering.is_le()).into_dyn(),
                BinaryOp::Lt => cmp.map(|ordering| ordering.is_lt()).into_dyn(),
                _ => unreachable!(),
            };
            Ok(P::wrap_property(out))
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            let lhs = expect_integer_expression(language, diagnostics, build_ctx, lhs_node)?;
            let rhs = expect_integer_expression(language, diagnostics, build_ctx, rhs_node)?;
            let build = |op: fn(i64, i64) -> Option<i64>, msg: fn(i64) -> &'static str| {
                (lhs, rhs).and_then(move |(l, r)| {
                    op(l, r).ok_or_else(|| TemplatePropertyError(msg(r).into()))
                })
            };
            let out = match op {
                BinaryOp::Add => build(i64::checked_add, |_| "Attempt to add with overflow"),
                BinaryOp::Sub => build(i64::checked_sub, |_| "Attempt to subtract with overflow"),
                BinaryOp::Mul => build(i64::checked_mul, |_| "Attempt to multiply with overflow"),
                BinaryOp::Div => build(i64::checked_div, |r| {
                    if r == 0 {
                        "Attempt to divide by zero"
                    } else {
                        "Attempt to divide with overflow"
                    }
                }),
                BinaryOp::Rem => build(i64::checked_rem, |r| {
                    if r == 0 {
                        "Attempt to divide by zero"
                    } else {
                        "Attempt to divide with overflow"
                    }
                }),
                _ => unreachable!(),
            };
            Ok(out.into_dyn_wrapped())
        }
    }
}

fn register_byte_string_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<BString>();
    methods.insert(
        "len",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(|s| Ok(i64::try_from(s.len())?));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "contains",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            // TODO: or .try_into_byte_string() to disable implicit type cast?
            let needle_property =
                expect_byte_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property)
                .map(|(haystack, needle)| haystack.contains_str(&needle));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "match",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle = template_parser::expect_string_pattern(needle_node)?;
            let out_property = match_string_like(self_property, needle);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "starts_with",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_byte_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property)
                .map(|(haystack, needle)| haystack.starts_with(&needle));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "ends_with",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_byte_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property)
                .map(|(haystack, needle)| haystack.ends_with(&needle));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "remove_prefix",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_byte_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property).map(|(haystack, needle)| {
                haystack
                    .strip_prefix(&**needle)
                    .map(BString::from)
                    .unwrap_or(haystack)
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "remove_suffix",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_byte_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property).map(|(haystack, needle)| {
                haystack
                    .strip_suffix(&**needle)
                    .map(BString::from)
                    .unwrap_or(haystack)
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "trim",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| BString::from(s.trim_ascii()));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "trim_start",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| BString::from(s.trim_ascii_start()));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "trim_end",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| BString::from(s.trim_ascii_end()));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "substr",
        |language, diagnostics, build_ctx, self_property, function| {
            let ([start_idx_node], [end_idx_node]) = function.expect_arguments()?;
            let start_idx_property =
                expect_isize_expression(language, diagnostics, build_ctx, start_idx_node)?;
            let end_idx_property = end_idx_node
                .map(|node| expect_isize_expression(language, diagnostics, build_ctx, node))
                .transpose()?;
            let out_property = (self_property, start_idx_property, end_idx_property).map(
                |(s, start_idx, end_idx)| {
                    let start_idx = clamp_signed_bytes_index(&s, start_idx);
                    let end_idx = end_idx.map_or(s.len(), |idx| clamp_signed_bytes_index(&s, idx));
                    BString::from(s.get(start_idx..end_idx).unwrap_or_default())
                },
            );
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "first_line",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property =
                self_property.map(|s| s.lines().next().map(BString::from).unwrap_or_default());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "lines",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.lines().map(BString::from).collect_vec());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "split",
        |language, diagnostics, build_ctx, self_property, function| {
            let ([separator_node], [limit_node]) = function.expect_arguments()?;
            let pattern = template_parser::expect_string_pattern(separator_node)?;
            if let Some(limit_node) = limit_node {
                let limit_property =
                    expect_usize_expression(language, diagnostics, build_ctx, limit_node)?;
                let out_property = splitn_string_like(self_property, pattern, limit_property);
                Ok(out_property.into_dyn_wrapped())
            } else {
                let out_property = split_string_like(self_property, pattern);
                Ok(out_property.into_dyn_wrapped())
            }
        },
    );
    methods.insert(
        "replace",
        |language, diagnostics, build_ctx, self_property, function| {
            let ([pattern_node, replacement_node], [limit_node]) = function.expect_arguments()?;
            let pattern = template_parser::expect_string_pattern(pattern_node)?;
            let replacement_property = expect_byte_stringify_expression(
                language,
                diagnostics,
                build_ctx,
                replacement_node,
            )?;
            if let Some(limit_node) = limit_node {
                let limit_property =
                    expect_usize_expression(language, diagnostics, build_ctx, limit_node)?;
                let out_property = replacen_string_like(
                    self_property,
                    pattern,
                    replacement_property,
                    limit_property,
                );
                Ok(out_property.into_dyn_wrapped())
            } else {
                let out_property =
                    replace_all_string_like(self_property, pattern, replacement_property);
                Ok(out_property.into_dyn_wrapped())
            }
        },
    );
    methods.insert(
        "upper",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| BString::from(s.to_ascii_uppercase()));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "lower",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| BString::from(s.to_ascii_lowercase()));
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_string_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<String>();
    methods.insert(
        "len",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(|s| Ok(i64::try_from(s.len())?));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "contains",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            // TODO: or .try_into_string() to disable implicit type cast?
            let needle_property =
                expect_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property)
                .map(|(haystack, needle)| haystack.contains(&needle));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "match",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle = template_parser::expect_string_pattern(needle_node)?;
            let out_property = match_string_like(self_property, needle);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "starts_with",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property)
                .map(|(haystack, needle)| haystack.starts_with(&needle));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "ends_with",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property)
                .map(|(haystack, needle)| haystack.ends_with(&needle));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "remove_prefix",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property).map(|(haystack, needle)| {
                haystack
                    .strip_prefix(&needle)
                    .map(ToOwned::to_owned)
                    .unwrap_or(haystack)
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "remove_suffix",
        |language, diagnostics, build_ctx, self_property, function| {
            let [needle_node] = function.expect_exact_arguments()?;
            let needle_property =
                expect_stringify_expression(language, diagnostics, build_ctx, needle_node)?;
            let out_property = (self_property, needle_property).map(|(haystack, needle)| {
                haystack
                    .strip_suffix(&needle)
                    .map(ToOwned::to_owned)
                    .unwrap_or(haystack)
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "trim",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.trim().to_owned());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "trim_start",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.trim_start().to_owned());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "trim_end",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.trim_end().to_owned());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "substr",
        |language, diagnostics, build_ctx, self_property, function| {
            let ([start_idx_node], [end_idx_node]) = function.expect_arguments()?;
            let start_idx_property =
                expect_isize_expression(language, diagnostics, build_ctx, start_idx_node)?;
            let end_idx_property = end_idx_node
                .map(|node| expect_isize_expression(language, diagnostics, build_ctx, node))
                .transpose()?;
            let out_property = (self_property, start_idx_property, end_idx_property).map(
                |(s, start_idx, end_idx)| {
                    let start_idx = string_index_to_char_boundary(&s, start_idx);
                    let end_idx =
                        end_idx.map_or(s.len(), |idx| string_index_to_char_boundary(&s, idx));
                    s.get(start_idx..end_idx).unwrap_or_default().to_owned()
                },
            );
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "first_line",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property =
                self_property.map(|s| s.lines().next().unwrap_or_default().to_string());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "lines",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.lines().map(|l| l.to_owned()).collect_vec());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "split",
        |language, diagnostics, build_ctx, self_property, function| {
            let ([separator_node], [limit_node]) = function.expect_arguments()?;
            let pattern = template_parser::expect_string_pattern(separator_node)?;
            if let Some(limit_node) = limit_node {
                let limit_property =
                    expect_usize_expression(language, diagnostics, build_ctx, limit_node)?;
                let out_property = splitn_string_like(self_property, pattern, limit_property);
                Ok(out_property.into_dyn_wrapped())
            } else {
                let out_property = split_string_like(self_property, pattern);
                Ok(out_property.into_dyn_wrapped())
            }
        },
    );
    methods.insert(
        "replace",
        |language, diagnostics, build_ctx, self_property, function| {
            let ([pattern_node, replacement_node], [limit_node]) = function.expect_arguments()?;
            let pattern = template_parser::expect_string_pattern(pattern_node)?;
            let replacement_property =
                expect_stringify_expression(language, diagnostics, build_ctx, replacement_node)?;
            if let Some(limit_node) = limit_node {
                let limit_property =
                    expect_usize_expression(language, diagnostics, build_ctx, limit_node)?;
                let out_property = replacen_string_like(
                    self_property,
                    pattern,
                    replacement_property,
                    limit_property,
                );
                Ok(out_property.into_dyn_wrapped())
            } else {
                let out_property =
                    replace_all_string_like(self_property, pattern, replacement_property);
                Ok(out_property.into_dyn_wrapped())
            }
        },
    );
    methods.insert(
        "upper",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.to_uppercase());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "lower",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| s.to_lowercase());
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "escape_json",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|s| serde_json::to_string(&s).unwrap());
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

trait StringLike: AsRef<[u8]> + Sized {
    fn from_bytes(bytes: &[u8]) -> Result<Self, TemplatePropertyError>;
}

impl StringLike for BString {
    fn from_bytes(bytes: &[u8]) -> Result<Self, TemplatePropertyError> {
        Ok(bytes.into())
    }
}

impl StringLike for String {
    fn from_bytes(bytes: &[u8]) -> Result<Self, TemplatePropertyError> {
        Ok(str::from_utf8(bytes)?.to_owned())
    }
}

fn match_string_like<S: StringLike>(
    self_property: impl TemplateProperty<Output = S>,
    needle: StringPattern,
) -> impl TemplateProperty<Output = S> {
    let regex = needle.to_regex();
    self_property.and_then(move |haystack| {
        // We don't have optional strings, so "" is the right null value.
        S::from_bytes(regex.find(haystack.as_ref()).map_or(b"", |m| m.as_bytes()))
    })
}

fn split_string_like<S: StringLike>(
    self_property: impl TemplateProperty<Output = S>,
    pattern: StringPattern,
) -> impl TemplateProperty<Output = Vec<S>> {
    let regex = pattern.to_regex();
    self_property
        .and_then(move |haystack| regex.split(haystack.as_ref()).map(S::from_bytes).collect())
}

fn splitn_string_like<S: StringLike>(
    self_property: impl TemplateProperty<Output = S>,
    pattern: StringPattern,
    limit_property: impl TemplateProperty<Output = usize>,
) -> impl TemplateProperty<Output = Vec<S>> {
    let regex = pattern.to_regex();
    (self_property, limit_property).and_then(move |(haystack, limit)| {
        regex
            .splitn(haystack.as_ref(), limit)
            .map(S::from_bytes)
            .collect()
    })
}

fn replace_all_string_like<S: StringLike>(
    self_property: impl TemplateProperty<Output = S>,
    pattern: StringPattern,
    replacement_property: impl TemplateProperty<Output = S>,
) -> impl TemplateProperty<Output = S> {
    let regex = pattern.to_regex();
    (self_property, replacement_property).and_then(move |(haystack, replacement)| {
        S::from_bytes(&regex.replace_all(haystack.as_ref(), replacement.as_ref()))
    })
}

fn replacen_string_like<S: StringLike>(
    self_property: impl TemplateProperty<Output = S>,
    pattern: StringPattern,
    replacement_property: impl TemplateProperty<Output = S>,
    limit_property: impl TemplateProperty<Output = usize>,
) -> impl TemplateProperty<Output = S> {
    let regex = pattern.to_regex();
    (self_property, replacement_property, limit_property).and_then(
        move |(haystack, replacement, limit)| {
            if limit == 0 {
                // We need to special-case zero because regex.replacen(_, 0, _)
                // replaces all occurrences, and we want zero to mean no
                // occurrences are replaced.
                Ok(haystack)
            } else {
                S::from_bytes(&regex.replacen(haystack.as_ref(), limit, replacement.as_ref()))
            }
        },
    )
}

/// Clamps the given index. Negative index counts from the end.
fn clamp_signed_bytes_index(s: &[u8], i: isize) -> usize {
    let magnitude = i.unsigned_abs();
    if i < 0 {
        s.len().saturating_sub(magnitude)
    } else {
        magnitude.min(s.len())
    }
}

/// Clamps and aligns the given index `i` to char boundary.
///
/// Negative index counts from the end. If the index isn't at a char boundary,
/// it will be rounded towards 0 (left or right depending on the sign.)
fn string_index_to_char_boundary(s: &str, i: isize) -> usize {
    let p = clamp_signed_bytes_index(s.as_bytes(), i);
    if i < 0 {
        s.ceil_char_boundary(p)
    } else {
        s.floor_char_boundary(p)
    }
}

fn register_config_value_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<ConfigValueWrapper>();
    // These methods are called "as_<type>", not "to_<type>" to clarify that
    // they'll never convert types (e.g. integer to string.) Since templater
    // doesn't provide binding syntax, there's no need to distinguish between
    // reference and consuming access.
    methods.insert(
        "as_boolean",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(ConfigValueWrapper::extract::<bool>);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "as_integer",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(ConfigValueWrapper::extract::<i64>);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "as_string",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(ConfigValueWrapper::extract::<String>);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "as_string_list",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(ConfigValueWrapper::extract::<Vec<String>>);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    // TODO: add is_<type>() -> Boolean?
    // TODO: add .get(key) -> ConfigValue or Option<ConfigValue>?
}

fn register_fs_path_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<PathBuf>();
    methods.insert(
        "absolute",
        |language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let cwd = language.current_dir().to_owned();
            let out_property = self_property.map(move |path| cwd.join(path));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "relative",
        |language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let cwd = language.current_dir().to_owned();
            let out_property = self_property.map(move |path| file_util::relative_path(&cwd, &path));
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_signature_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<Signature>();
    methods.insert(
        "name",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|signature| signature.name);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "email",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|signature| Email(signature.email));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "timestamp",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|signature| signature.timestamp);
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_email_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<Email>();
    methods.insert(
        "local",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|email| {
                let (local, _) = text_util::split_email(&email.0);
                local.to_owned()
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "domain",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|email| {
                let (_, domain) = text_util::split_email(&email.0);
                domain.unwrap_or_default().to_owned()
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_size_hint_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<SizeHint>();
    methods.insert(
        "lower",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(|(lower, _)| Ok(i64::try_from(lower)?));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "upper",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property =
                self_property.and_then(|(_, upper)| Ok(upper.map(i64::try_from).transpose()?));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "exact",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(|(lower, upper)| {
                let exact = (Some(lower) == upper).then_some(lower);
                Ok(exact.map(i64::try_from).transpose()?)
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "zero",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|(_, upper)| upper == Some(0));
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_regex_captures_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<RegexCaptures>();
    methods.insert(
        "len",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property =
                self_property.and_then(|captures| Ok(i64::try_from(captures.len())?));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "get",
        |language, diagnostics, build_ctx, self_property, function| {
            let [index_node] = function.expect_exact_arguments()?;
            let index = expect_usize_expression(language, diagnostics, build_ctx, index_node)?;
            let out_property = (self_property, index).and_then(|(captures, index)| {
                captures.get(index).ok_or_else(|| {
                    TemplatePropertyError(
                        format!("Could not get capture group with index {index}").into(),
                    )
                })
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "name",
        |language, diagnostics, build_ctx, self_property, function| {
            let [name_node] = function.expect_exact_arguments()?;
            let name = expect_stringify_expression(language, diagnostics, build_ctx, name_node)?;
            let out_property = (self_property, name).and_then(move |(c, name)| {
                c.name(&name).ok_or_else(|| {
                    TemplatePropertyError(
                        format!("Could not get capture group with name {name}").into(),
                    )
                })
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_timestamp_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<Timestamp>();
    methods.insert(
        "ago",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let now = Timestamp::now();
            let format = timeago::Formatter::new();
            let out_property = self_property.and_then(move |timestamp| {
                Ok(time_util::format_duration(&timestamp, &now, &format)?)
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "format",
        |language, diagnostics, build_ctx, self_property, function| {
            let [format_node] = function.expect_exact_arguments()?;
            let format_property =
                expect_stringify_expression(language, diagnostics, build_ctx, format_node)?;
            if let Ok(format) = format_property.extract() {
                template_parser::catch_aliases(diagnostics, format_node, |_diagnostics, node| {
                    time_util::validate_format(&format).map_err(|err| {
                        TemplateParseError::expression("Invalid time format", node.span)
                            .with_source(err)
                    })
                })?;
                let out_property = self_property.and_then(move |timestamp| {
                    Ok(time_util::format_absolute_timestamp_with(
                        &timestamp, &format,
                    )?)
                });
                Ok(out_property.into_dyn_wrapped())
            } else {
                let out_property =
                    (self_property, format_property).and_then(move |(timestamp, format)| {
                        time_util::validate_format(&format)?;
                        Ok(time_util::format_absolute_timestamp_with(
                            &timestamp, &format,
                        )?)
                    });
                Ok(out_property.into_dyn_wrapped())
            }
        },
    );
    methods.insert(
        "utc",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|mut timestamp| {
                timestamp.tz_offset = 0;
                timestamp
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "local",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let tz_offset = std::env::var("JJ_TZ_OFFSET_MINS")
                .ok()
                .and_then(|tz_string| tz_string.parse::<i32>().ok())
                .unwrap_or_else(|| jiff::ZonedDateTime::now().offset().seconds() / 60);
            let out_property = self_property.map(move |mut timestamp| {
                timestamp.tz_offset = tz_offset;
                timestamp
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
    for name in ["after", "before"] {
        methods.insert(
            name,
            |_language, diagnostics, _build_ctx, self_property, function| {
                let [date_pattern_node] = function.expect_exact_arguments()?;
                let now = jiff::ZonedDateTime::now();
                let date_pattern = template_parser::catch_aliases(
                    diagnostics,
                    date_pattern_node,
                    |_diagnostics, node| {
                        let date_pattern = template_parser::expect_string_literal(node)?;
                        DatePattern::from_str_kind(date_pattern, function.name, now).map_err(
                            |err| {
                                TemplateParseError::expression("Invalid date pattern", node.span)
                                    .with_source(err)
                            },
                        )
                    },
                )?;
                let out_property =
                    self_property.map(move |timestamp| date_pattern.matches(&timestamp));
                Ok(out_property.into_dyn_wrapped())
            },
        );
    }
    methods.insert(
        "since",
        |language, diagnostics, build_ctx, self_property, function| {
            let [date_node] = function.expect_exact_arguments()?;
            let date_property =
                expect_timestamp_expression(language, diagnostics, build_ctx, date_node)?;
            let out_property =
                (self_property, date_property).and_then(move |(self_timestamp, arg_timestamp)| {
                    Ok(TimestampRange {
                        start: arg_timestamp,
                        end: self_timestamp,
                    })
                });
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn register_timestamp_range_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let mut methods = table.register_methods::<TimestampRange>();
    methods.insert(
        "start",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|time_range| time_range.start);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "end",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|time_range| time_range.end);
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "duration",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            // TODO: Introduce duration type, and move formatting to it.
            let out_property = self_property.and_then(|time_range| {
                let mut f = timeago::Formatter::new();
                f.min_unit(timeago::TimeUnit::Microseconds).ago("");
                let duration = time_util::format_duration(&time_range.start, &time_range.end, &f)?;
                if duration == "now" {
                    Ok("less than a microsecond".to_owned())
                } else {
                    Ok(duration)
                }
            });
            Ok(out_property.into_dyn_wrapped())
        },
    );
}

fn builtin_list_template_methods<'a, L: TemplateLanguage<'a> + ?Sized>()
-> BuildListTemplateMethodFnMap<'a, L> {
    // Not using maplit::hashmap!{} or custom declarative macro here because
    // code completion inside macro is quite restricted.
    let mut map = BuildListTemplateMethodFnMap::<L>::new();
    map.insert(
        "join",
        |language, diagnostics, build_ctx, self_template, function| {
            let [separator_node] = function.expect_exact_arguments()?;
            let separator =
                expect_template_expression(language, diagnostics, build_ctx, separator_node)?;
            Ok(TemplatePropertyKind::wrap_template(
                self_template.join(separator),
            ))
        },
    );
    map
}

/// Registers methods for dynamically typed lists.
fn register_value_list_methods<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    let methods = &mut table.value_list_methods;
    methods.insert(
        "join",
        |language, diagnostics, build_ctx, item_ty_spec, self_property, function| {
            let registry = language.type_registry();
            let [separator_node] = function.expect_exact_arguments()?;
            let separator =
                expect_template_expression(language, diagnostics, build_ctx, separator_node)?;
            let format_item =
                try_make_value_template_fn(item_ty_spec, registry).ok_or_else(|| {
                    let actual = value_type_name(item_ty_spec, registry);
                    TemplateParseError::expected_type("Template", actual, function.name_span)
                })?;
            let list_property = self_property.map(|repr| {
                let list = TemplateValueList::try_from_repr(repr).expect("list type");
                list.items
            });
            let template =
                ListPropertyTemplate::new(list_property, separator, move |formatter, repr| {
                    format_item(repr).format(formatter)
                });
            Ok(TemplatePropertyKind::wrap_template(Box::new(template)))
        },
    );
}

/// Registers list methods for formattable values.
pub fn register_formattable_list_methods<'a, L, O>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
    O: OptionalTemplateValue + TemplateValue + Template + Clone,
    O::Optional: TemplateValue,
    Vec<O>: TemplateValue,
{
    register_unformattable_list_methods::<L, O>(table);
    let mut methods = table.register_methods::<Vec<O>>();
    methods.insert(
        "join",
        |language, diagnostics, build_ctx, self_property, function| {
            let [separator_node] = function.expect_exact_arguments()?;
            let separator =
                expect_template_expression(language, diagnostics, build_ctx, separator_node)?;
            let template =
                ListPropertyTemplate::new(self_property, separator, |formatter, item| {
                    item.format(formatter)
                });
            Ok(TemplatePropertyKind::wrap_template(Box::new(template)))
        },
    );
}

/// Registers list methods for unformattable values.
pub fn register_unformattable_list_methods<'a, L, O>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
    O: OptionalTemplateValue + TemplateValue + Clone,
    O::Optional: TemplateValue,
    Vec<O>: TemplateValue,
{
    let mut methods = table.register_methods::<Vec<O>>();
    type P<'a> = TemplatePropertyKind<'a>;
    methods.insert(
        "len",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.and_then(|items| Ok(i64::try_from(items.len())?));
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "filter",
        |language, diagnostics, build_ctx, self_property, function| {
            let out_property: BoxedTemplateProperty<'a, Vec<O>> =
                build_filter_operation(language, diagnostics, build_ctx, self_property, function)?;
            Ok(P::wrap_property(out_property))
        },
    );
    methods.insert(
        "map",
        |language, diagnostics, build_ctx, self_property, function| {
            build_map_operation(language, diagnostics, build_ctx, self_property, function)
        },
    );
    methods.insert(
        "any",
        |language, diagnostics, build_ctx, self_property, function| {
            let out_property =
                build_any_operation(language, diagnostics, build_ctx, self_property, function)?;
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "all",
        |language, diagnostics, build_ctx, self_property, function| {
            let out_property =
                build_all_operation(language, diagnostics, build_ctx, self_property, function)?;
            Ok(out_property.into_dyn_wrapped())
        },
    );
    methods.insert(
        "first",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|items| O::from_option(items.into_iter().next()));
            Ok(P::wrap_property(out_property.into_dyn()))
        },
    );
    methods.insert(
        "last",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|mut items| O::from_option(items.pop()));
            Ok(P::wrap_property(out_property.into_dyn()))
        },
    );
    methods.insert(
        "get",
        |language, diagnostics, build_ctx, self_property, function| {
            let [index_node] = function.expect_exact_arguments()?;
            let index = expect_usize_expression(language, diagnostics, build_ctx, index_node)?;
            let out_property = (self_property, index).map(|(mut items, index)| {
                O::from_option((index < items.len()).then(|| items.remove(index)))
            });
            Ok(P::wrap_property(out_property.into_dyn()))
        },
    );
    methods.insert(
        "reverse",
        |_language, _diagnostics, _build_ctx, self_property, function| {
            function.expect_no_arguments()?;
            let out_property = self_property.map(|mut items| {
                items.reverse();
                items
            });
            Ok(P::wrap_property(out_property.into_dyn()))
        },
    );
    methods.insert(
        "skip",
        |language, diagnostics, build_ctx, self_property, function| {
            let [count_node] = function.expect_exact_arguments()?;
            let count = expect_usize_expression(language, diagnostics, build_ctx, count_node)?;
            let out_property = (self_property, count)
                .map(|(items, count)| items.into_iter().skip(count).collect_vec());
            Ok(P::wrap_property(out_property.into_dyn()))
        },
    );
    methods.insert(
        "take",
        |language, diagnostics, build_ctx, self_property, function| {
            let [count_node] = function.expect_exact_arguments()?;
            let count = expect_usize_expression(language, diagnostics, build_ctx, count_node)?;
            let out_property = (self_property, count)
                .map(|(items, count)| items.into_iter().take(count).collect_vec());
            Ok(P::wrap_property(out_property.into_dyn()))
        },
    );
}

/// Builds expression that extracts iterable property and filters its items.
fn build_filter_operation<'a, L, O, P, B>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    self_property: P,
    function: &FunctionCallNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, B>>
where
    L: TemplateLanguage<'a> + ?Sized,
    O: TemplateValue + Clone,
    P: TemplateProperty + 'a,
    P::Output: IntoIterator<Item = O>,
    B: FromIterator<O>,
{
    let [lambda_node] = function.expect_exact_arguments()?;
    let item_placeholder = PropertyPlaceholder::new();
    let item_predicate = catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        lambda_node,
        |diagnostics, build_ctx, node| {
            let lambda = template_parser::expect_lambda(node)?;
            build_lambda_expression(
                build_ctx,
                lambda,
                &[&|| Expression::unlabeled(item_placeholder.clone().into_dyn_wrapped())],
                |build_ctx, body| expect_boolean_expression(language, diagnostics, build_ctx, body),
            )
        },
    )?;
    let out_property = self_property.and_then(move |items| {
        items
            .into_iter()
            .filter_map(|item| {
                // Evaluate predicate with the current item
                item_placeholder.set(item);
                let result = item_predicate.extract();
                let item = item_placeholder.take().unwrap();
                result.map(|pred| pred.then_some(item)).transpose()
            })
            .collect()
    });
    Ok(out_property.into_dyn())
}

/// Builds expression that extracts iterable property and applies template to
/// each item.
fn build_map_operation<'a, L, O, P>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    self_property: P,
    function: &FunctionCallNode,
) -> TemplateParseResult<TemplatePropertyKind<'a>>
where
    L: TemplateLanguage<'a> + ?Sized,
    O: TemplateValue + Clone,
    P: TemplateProperty + 'a,
    P::Output: IntoIterator<Item = O>,
{
    let [lambda_node] = function.expect_exact_arguments()?;
    let item_placeholder = PropertyPlaceholder::new();
    let mapped_item = catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        lambda_node,
        |diagnostics, build_ctx, node| {
            let lambda = template_parser::expect_lambda(node)?;
            build_lambda_expression(
                build_ctx,
                lambda,
                &[&|| Expression::unlabeled(item_placeholder.clone().into_dyn_wrapped())],
                |build_ctx, body| {
                    expect_value_wrapper_expression(language, diagnostics, build_ctx, body)
                },
            )
        },
    )?;
    match mapped_item {
        MaybeLegacy::Value(mapped_value) => {
            let list = TemplateValueList::empty(mapped_value.ty_spec.into());
            let ty_spec = TemplateValueTypeSpec::Type(list.value_type());
            let mapped = mapped_value.property;
            let property = self_property
                .and_then(move |values| {
                    let items = values
                        .into_iter()
                        .map(|v| item_placeholder.with_value(v, || mapped.extract()))
                        .try_collect()?;
                    Ok(list.with_items(items).into_repr())
                })
                .into_dyn();
            let value = ValueProperty { ty_spec, property };
            Ok(TemplatePropertyKind::Value(value))
        }
        MaybeLegacy::Legacy(mapped_item) => {
            let mapped =
                expect_legacy_template(mapped_item, language.type_registry(), lambda_node.span)?;
            let mapped_list = ListPropertyTemplate::new(
                self_property,
                Literal(" "), // separator
                move |formatter, item| {
                    item_placeholder.with_value(item, || mapped.format(formatter))
                },
            );
            Ok(TemplatePropertyKind::ListTemplate(Box::new(mapped_list)))
        }
    }
}

/// Builds expression that checks if any item in the list satisfies the
/// predicate.
fn build_any_operation<'a, L, O, P>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    self_property: P,
    function: &FunctionCallNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, bool>>
where
    L: TemplateLanguage<'a> + ?Sized,
    O: TemplateValue + Clone,
    P: TemplateProperty + 'a,
    P::Output: IntoIterator<Item = O>,
{
    let [lambda_node] = function.expect_exact_arguments()?;
    let item_placeholder = PropertyPlaceholder::new();
    let item_predicate = catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        lambda_node,
        |diagnostics, build_ctx, node| {
            let lambda = template_parser::expect_lambda(node)?;
            build_lambda_expression(
                build_ctx,
                lambda,
                &[&|| Expression::unlabeled(item_placeholder.clone().into_dyn_wrapped())],
                |build_ctx, body| expect_boolean_expression(language, diagnostics, build_ctx, body),
            )
        },
    )?;

    let out_property = self_property.and_then(move |items| {
        items
            .into_iter()
            .map(|item| item_placeholder.with_value(item, || item_predicate.extract()))
            .process_results(|mut predicates| predicates.any(|p| p))
    });
    Ok(out_property.into_dyn())
}

/// Builds expression that checks if all items in the list satisfy the
/// predicate.
fn build_all_operation<'a, L, O, P>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    self_property: P,
    function: &FunctionCallNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, bool>>
where
    L: TemplateLanguage<'a> + ?Sized,
    O: TemplateValue + Clone,
    P: TemplateProperty + 'a,
    P::Output: IntoIterator<Item = O>,
{
    let [lambda_node] = function.expect_exact_arguments()?;
    let item_placeholder = PropertyPlaceholder::new();
    let item_predicate = catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        lambda_node,
        |diagnostics, build_ctx, node| {
            let lambda = template_parser::expect_lambda(node)?;
            build_lambda_expression(
                build_ctx,
                lambda,
                &[&|| Expression::unlabeled(item_placeholder.clone().into_dyn_wrapped())],
                |build_ctx, body| expect_boolean_expression(language, diagnostics, build_ctx, body),
            )
        },
    )?;

    let out_property = self_property.and_then(move |items| {
        items
            .into_iter()
            .map(|item| item_placeholder.with_value(item, || item_predicate.extract()))
            .process_results(|mut predicates| predicates.all(|p| p))
    });
    Ok(out_property.into_dyn())
}

/// Builds lambda expression to be evaluated with the provided arguments.
/// `arg_fns` is usually an array of wrapped [`PropertyPlaceholder`]s.
fn build_lambda_expression<'a, 'i, T>(
    build_ctx: &BuildContext<'a, 'i>,
    lambda: &LambdaNode<'i>,
    arg_fns: &[&'i dyn Fn() -> Expression<'a>],
    build_body: impl FnOnce(&BuildContext<'a, 'i>, &ExpressionNode<'i>) -> TemplateParseResult<T>,
) -> TemplateParseResult<T> {
    if lambda.params.len() != arg_fns.len() {
        return Err(TemplateParseError::expression(
            format!("Expected {} lambda parameters", arg_fns.len()),
            lambda.params_span,
        ));
    }
    let mut local_variables = build_ctx.local_variables.clone();
    local_variables.extend(iter::zip(&lambda.params, arg_fns));
    let inner_build_ctx = BuildContext {
        local_variables,
        caller_locals: build_ctx.caller_locals.clone(),
        self_variable: build_ctx.self_variable,
    };
    build_body(&inner_build_ctx, &lambda.body)
}

fn register_functions<'a, L>(table: &mut TemplateSymbolTable<'a, L>)
where
    L: TemplateLanguage<'a> + ?Sized,
{
    type P<'a> = TemplatePropertyKind<'a>;
    let mut functions = table.register_functions();
    functions.insert("fill", |language, diagnostics, build_ctx, function| {
        let ([width_node, content_node], [break_words_node]) =
            function.expect_named_arguments(&["", "", "break_words"])?;
        let width = expect_usize_expression(language, diagnostics, build_ctx, width_node)?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let break_words = break_words_node
            .map(|node| expect_boolean_expression(language, diagnostics, build_ctx, node))
            .transpose()?;
        let template = ReformatTemplate::new(content, move |formatter, recorded| {
            match (width.extract(), break_words.extract()) {
                (Ok(width), Ok(break_words)) => text_util::write_wrapped(
                    formatter.as_mut(),
                    recorded,
                    width,
                    break_words.unwrap_or(false),
                ),
                (Err(err), _) | (_, Err(err)) => formatter.handle_error(err),
            }
        });
        Ok(P::wrap_template(Box::new(template)))
    });
    functions.insert("indent", |language, diagnostics, build_ctx, function| {
        let [prefix_node, content_node] = function.expect_exact_arguments()?;
        let prefix = expect_template_expression(language, diagnostics, build_ctx, prefix_node)?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let template = ReformatTemplate::new(content, move |formatter, recorded| {
            let rewrap = formatter.rewrap_fn();
            text_util::write_indented(formatter.as_mut(), recorded, |formatter| {
                prefix.format(&mut rewrap(formatter))
            })
        });
        Ok(P::wrap_template(Box::new(template)))
    });
    functions.insert("pad_start", |language, diagnostics, build_ctx, function| {
        let ([width_node, content_node], [fill_char_node]) =
            function.expect_named_arguments(&["", "", "fill_char"])?;
        let width = expect_usize_expression(language, diagnostics, build_ctx, width_node)?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let fill_char = fill_char_node
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .transpose()?;
        let template = new_pad_template(content, fill_char, width, text_util::write_padded_start);
        Ok(P::wrap_template(template))
    });
    functions.insert("pad_end", |language, diagnostics, build_ctx, function| {
        let ([width_node, content_node], [fill_char_node]) =
            function.expect_named_arguments(&["", "", "fill_char"])?;
        let width = expect_usize_expression(language, diagnostics, build_ctx, width_node)?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let fill_char = fill_char_node
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .transpose()?;
        let template = new_pad_template(content, fill_char, width, text_util::write_padded_end);
        Ok(P::wrap_template(template))
    });
    functions.insert(
        "pad_centered",
        |language, diagnostics, build_ctx, function| {
            let ([width_node, content_node], [fill_char_node]) =
                function.expect_named_arguments(&["", "", "fill_char"])?;
            let width = expect_usize_expression(language, diagnostics, build_ctx, width_node)?;
            let content =
                expect_template_expression(language, diagnostics, build_ctx, content_node)?;
            let fill_char = fill_char_node
                .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
                .transpose()?;
            let template =
                new_pad_template(content, fill_char, width, text_util::write_padded_centered);
            Ok(P::wrap_template(template))
        },
    );
    functions.insert(
        "truncate_start",
        |language, diagnostics, build_ctx, function| {
            let ([width_node, content_node], [ellipsis_node]) =
                function.expect_named_arguments(&["", "", "ellipsis"])?;
            let width = expect_usize_expression(language, diagnostics, build_ctx, width_node)?;
            let content =
                expect_template_expression(language, diagnostics, build_ctx, content_node)?;
            let ellipsis = ellipsis_node
                .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
                .transpose()?;
            let template =
                new_truncate_template(content, ellipsis, width, text_util::write_truncated_start);
            Ok(P::wrap_template(template))
        },
    );
    functions.insert(
        "truncate_end",
        |language, diagnostics, build_ctx, function| {
            let ([width_node, content_node], [ellipsis_node]) =
                function.expect_named_arguments(&["", "", "ellipsis"])?;
            let width = expect_usize_expression(language, diagnostics, build_ctx, width_node)?;
            let content =
                expect_template_expression(language, diagnostics, build_ctx, content_node)?;
            let ellipsis = ellipsis_node
                .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
                .transpose()?;
            let template =
                new_truncate_template(content, ellipsis, width, text_util::write_truncated_end);
            Ok(P::wrap_template(template))
        },
    );
    functions.insert("hash", |language, diagnostics, build_ctx, function| {
        let [content_node] = function.expect_exact_arguments()?;
        let content = expect_stringify_expression(language, diagnostics, build_ctx, content_node)?;
        let result = content.map(|c| hex_util::encode_hex(blake2b_hash(&c).as_ref()));
        Ok(result.into_dyn_wrapped())
    });
    functions.insert("label", |language, diagnostics, build_ctx, function| {
        let [label_node, content_node] = function.expect_exact_arguments()?;
        let label_property =
            expect_stringify_expression(language, diagnostics, build_ctx, label_node)?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let labels =
            label_property.map(|s| s.split_whitespace().map(ToString::to_string).collect());
        Ok(P::wrap_template(Box::new(LabelTemplate::new(
            content, labels,
        ))))
    });
    functions.insert(
        "raw_escape_sequence",
        |language, diagnostics, build_ctx, function| {
            let [content_node] = function.expect_exact_arguments()?;
            let content =
                expect_template_expression(language, diagnostics, build_ctx, content_node)?;
            Ok(P::wrap_template(Box::new(RawEscapeSequenceTemplate(
                content,
            ))))
        },
    );
    functions.insert("hyperlink", |language, diagnostics, build_ctx, function| {
        let ([url_node, text_node], [fallback_node]) = function.expect_arguments()?;
        let url = expect_stringify_expression(language, diagnostics, build_ctx, url_node)?;
        let text = expect_template_expression(language, diagnostics, build_ctx, text_node)?;
        let fallback = fallback_node
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .transpose()?;
        Ok(P::wrap_template(Box::new(HyperlinkTemplate::new(
            url, text, fallback,
        ))))
    });
    functions.insert("replace", |language, diagnostics, build_ctx, function| {
        let ([pattern_node, content_node, replacement_lambda_node], []) =
            function.expect_arguments()?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let pattern = template_parser::expect_string_pattern(pattern_node)?;

        let regex = pattern.to_regex();

        let captures_placeholder = PropertyPlaceholder::new();
        let replacement_template = catch_aliases_with_ctx(
            diagnostics,
            build_ctx,
            replacement_lambda_node,
            |diagnostics, build_ctx, node| {
                let lambda = template_parser::expect_lambda(node)?;
                build_lambda_expression(
                    build_ctx,
                    lambda,
                    &[&|| Expression::unlabeled(captures_placeholder.clone().into_dyn_wrapped())],
                    |build_ctx, body| {
                        expect_template_expression(language, diagnostics, build_ctx, body)
                    },
                )
            },
        )?;

        let template = new_replace_template(
            content,
            regex.clone(),
            captures_placeholder.clone(),
            move |formatter| replacement_template.format(formatter),
        );
        Ok(P::wrap_template(template))
    });
    functions.insert("stringify", |language, diagnostics, build_ctx, function| {
        let [content_node] = function.expect_exact_arguments()?;
        let content = expect_stringify_expression(language, diagnostics, build_ctx, content_node)?;
        Ok(P::wrap_property(content))
    });
    functions.insert("json", |language, diagnostics, build_ctx, function| {
        // TODO: Add pretty=true|false?
        let [value_node] = function.expect_exact_arguments()?;
        let value = expect_serialize_expression(language, diagnostics, build_ctx, value_node)?;
        let out_property = value.and_then(|v| Ok(serde_json::to_string(&v)?));
        Ok(out_property.into_dyn_wrapped())
    });
    functions.insert("if", |language, diagnostics, build_ctx, function| {
        let ([condition_node, true_node], [false_node]) = function.expect_arguments()?;
        let registry = language.type_registry();
        let condition =
            expect_boolean_expression(language, diagnostics, build_ctx, condition_node)?;
        let true_exp =
            expect_value_wrapper_expression(language, diagnostics, build_ctx, true_node)?;
        let false_exp = false_node
            .map(|node| expect_value_wrapper_expression(language, diagnostics, build_ctx, node))
            .transpose()?;
        match (true_exp, false_exp) {
            (MaybeLegacy::Value(then_arm), Some(MaybeLegacy::Value(else_arm))) => {
                let ty_spec = then_arm.ty_spec.and(else_arm.ty_spec, registry);
                let property = condition
                    .and_then(move |condition| match condition {
                        true => then_arm.property.extract(),
                        false => else_arm.property.extract(),
                    })
                    .into_dyn();
                let value = ValueProperty { ty_spec, property };
                Ok(TemplatePropertyKind::Value(value))
            }
            (MaybeLegacy::Value(then_arm), None) => {
                let ty_spec = TemplateValueTypeSpec::Any(AnyTemplateTypeOps {
                    serialize: false,
                    template: then_arm.ty_spec.to_any_ops(registry).template,
                });
                let property = condition
                    .and_then(move |condition| match condition {
                        true => then_arm.property.extract(),
                        // TODO: Represent the missing branch as None of the then-arm type.
                        // Until then, the empty string is only a placeholder for rendering.
                        // It must not imply that the result has String capabilities.
                        false => Ok(String::new().into_repr()),
                    })
                    .into_dyn();
                let value = ValueProperty { ty_spec, property };
                Ok(TemplatePropertyKind::Value(value))
            }
            (true_exp, false_exp) => {
                let true_template =
                    expect_legacy_template(true_exp.into_legacy(), registry, true_node.span)?;
                let false_template = false_exp
                    .map(|any| {
                        let node = false_node.unwrap();
                        expect_legacy_template(any.into_legacy(), registry, node.span)
                    })
                    .transpose()?;
                let template = ConditionalTemplate::new(condition, true_template, false_template);
                Ok(P::wrap_template(Box::new(template)))
            }
        }
    });
    functions.insert("try", |language, diagnostics, build_ctx, function| {
        let ([node], nodes) = function.expect_some_arguments()?;
        let registry = language.type_registry();
        let properties: MaybeLegacyExpressionVec = itertools::chain([node], nodes)
            .map(|node| expect_value_wrapper_expression(language, diagnostics, build_ctx, node))
            .try_collect()?;
        match properties {
            MaybeLegacy::Value(values) => {
                let ty_spec = values
                    .iter()
                    .map(|v| &v.ty_spec)
                    .cloned()
                    .reduce(|lty, rty| lty.and(rty, registry))
                    .expect("non-empty");
                let contents = values.into_iter().map(|v| v.property).collect();
                let property = TryList::new(contents).into_dyn();
                let value = ValueProperty { ty_spec, property };
                Ok(TemplatePropertyKind::Value(value))
            }
            MaybeLegacy::Legacy(properties) => {
                let contents = itertools::zip_eq(properties, itertools::chain([node], nodes))
                    .map(|(x, node)| expect_legacy_template(x, registry, node.span))
                    .try_collect()?;
                Ok(P::wrap_template(Box::new(TryList::new(contents))))
            }
        }
    });
    functions.insert("with", |language, diagnostics, build_ctx, function| {
        let ([_, _], _) = function.expect_some_arguments()?;
        let (lambda_node, value_nodes) = function.args.split_last().unwrap();
        // Eagerly validate each argument expression once so errors/diagnostics are reported, even
        // if the corresponding name binding is unused. Do not pass diagnostics to the arg closures
        // so that multiple usages don't duplicate any diagnostics.
        for value_node in value_nodes {
            drop(build_expression(
                language,
                diagnostics,
                build_ctx,
                value_node,
            )?);
        }
        // TODO: This is currently not as efficient because it does not cache
        // any computed values. The name bindings essentially act as temporary
        // template aliases, and the value expressions are re-evaluated on every
        // use. (Suggestion: maybe type-erased `PropertyPlaceholder`?)
        let arg_closures = value_nodes
            .iter()
            .map(|value_node| {
                move || {
                    build_expression(
                        language,
                        &mut TemplateDiagnostics::new(),
                        build_ctx,
                        value_node,
                    )
                    .unwrap()
                }
            })
            .collect_vec();
        let arg_fns = arg_closures
            .iter()
            .map(|f| f as &dyn Fn() -> Expression<'a>)
            .collect_vec();
        let body = catch_aliases_with_ctx(
            diagnostics,
            build_ctx,
            lambda_node,
            |diagnostics, build_ctx, node| {
                let lambda = template_parser::expect_lambda(node)?;
                build_lambda_expression(build_ctx, lambda, &arg_fns, |build_ctx, body| {
                    expect_value_wrapper_expression(language, diagnostics, build_ctx, body)
                })
            },
        )?;
        match body {
            MaybeLegacy::Value(body) => Ok(TemplatePropertyKind::Value(body)),
            MaybeLegacy::Legacy(body) => {
                let registry = language.type_registry();
                let template = expect_legacy_template(body, registry, lambda_node.span)?;
                Ok(P::wrap_template(template))
            }
        }
    });
    functions.insert("coalesce", |language, diagnostics, build_ctx, function| {
        let ([], content_nodes) = function.expect_some_arguments()?;
        let contents = content_nodes
            .iter()
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .try_collect()?;
        Ok(P::wrap_template(Box::new(CoalesceTemplate(contents))))
    });
    functions.insert("concat", |language, diagnostics, build_ctx, function| {
        let ([], content_nodes) = function.expect_some_arguments()?;
        let contents = content_nodes
            .iter()
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .try_collect()?;
        Ok(P::wrap_template(Box::new(ConcatTemplate(contents))))
    });
    functions.insert("join", |language, diagnostics, build_ctx, function| {
        let ([separator_node], content_nodes) = function.expect_some_arguments()?;
        let separator =
            expect_template_expression(language, diagnostics, build_ctx, separator_node)?;
        let contents = content_nodes
            .iter()
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .try_collect()?;
        Ok(P::wrap_template(Box::new(JoinTemplate::new(
            separator, contents,
        ))))
    });
    functions.insert("separate", |language, diagnostics, build_ctx, function| {
        let ([separator_node], content_nodes) = function.expect_some_arguments()?;
        let separator =
            expect_template_expression(language, diagnostics, build_ctx, separator_node)?;
        let contents = content_nodes
            .iter()
            .map(|node| expect_template_expression(language, diagnostics, build_ctx, node))
            .try_collect()?;
        Ok(P::wrap_template(Box::new(SeparateTemplate::new(
            separator, contents,
        ))))
    });
    functions.insert("surround", |language, diagnostics, build_ctx, function| {
        let [prefix_node, suffix_node, content_node] = function.expect_exact_arguments()?;
        let prefix = expect_template_expression(language, diagnostics, build_ctx, prefix_node)?;
        let suffix = expect_template_expression(language, diagnostics, build_ctx, suffix_node)?;
        let content = expect_template_expression(language, diagnostics, build_ctx, content_node)?;
        let template = ReformatTemplate::new(content, move |formatter, recorded| {
            if recorded.data().is_empty() {
                return Ok(());
            }
            prefix.format(formatter)?;
            recorded.replay(formatter.as_mut())?;
            suffix.format(formatter)?;
            Ok(())
        });
        Ok(P::wrap_template(Box::new(template)))
    });
    functions.insert("config", |language, diagnostics, build_ctx, function| {
        let [name_node] = function.expect_exact_arguments()?;
        let name_expression =
            expect_stringify_expression(language, diagnostics, build_ctx, name_node)?;
        if let Ok(name) = name_expression.extract() {
            let config_path: ConfigNamePathBuf =
                template_parser::catch_aliases(diagnostics, name_node, |_diagnostics, node| {
                    name.parse().map_err(|err| {
                        TemplateParseError::expression("Failed to parse config name", node.span)
                            .with_source(err)
                    })
                })?;
            let value = language
                .settings()
                .get_value(config_path)
                .optional()
                .map_err(|err| {
                    TemplateParseError::expression("Failed to get config value", function.name_span)
                        .with_source(err)
                })?;
            Ok(Literal(value.map(ConfigValueWrapper::new)).into_dyn_wrapped())
        } else {
            let settings = language.settings().clone();
            let out_property = name_expression.and_then(move |name| {
                let config_path: ConfigNamePathBuf = name.parse()?;
                let value = settings.get_value(config_path).optional()?;
                Ok(value.map(ConfigValueWrapper::new))
            });
            Ok(out_property.into_dyn_wrapped())
        }
    });
}

fn new_pad_template<'a, W>(
    content: Box<dyn Template + 'a>,
    fill_char: Option<Box<dyn Template + 'a>>,
    width: BoxedTemplateProperty<'a, usize>,
    write_padded: W,
) -> Box<dyn Template + 'a>
where
    W: Fn(&mut dyn Formatter, &FormatRecorder, &FormatRecorder, usize) -> io::Result<()> + 'a,
{
    let default_fill_char = FormatRecorder::with_data(" ");
    let template = ReformatTemplate::new(content, move |formatter, recorded| {
        let width = match width.extract() {
            Ok(width) => width,
            Err(err) => return formatter.handle_error(err),
        };
        let mut fill_char_recorder;
        let recorded_fill_char = if let Some(fill_char) = &fill_char {
            let rewrap = formatter.rewrap_fn();
            fill_char_recorder = FormatRecorder::new(formatter.maybe_color());
            fill_char.format(&mut rewrap(&mut fill_char_recorder))?;
            &fill_char_recorder
        } else {
            &default_fill_char
        };
        write_padded(formatter.as_mut(), recorded, recorded_fill_char, width)
    });
    Box::new(template)
}

fn new_truncate_template<'a, W>(
    content: Box<dyn Template + 'a>,
    ellipsis: Option<Box<dyn Template + 'a>>,
    width: BoxedTemplateProperty<'a, usize>,
    write_truncated: W,
) -> Box<dyn Template + 'a>
where
    W: Fn(&mut dyn Formatter, &FormatRecorder, &FormatRecorder, usize) -> io::Result<usize> + 'a,
{
    let default_ellipsis = FormatRecorder::with_data("");
    let template = ReformatTemplate::new(content, move |formatter, recorded| {
        let width = match width.extract() {
            Ok(width) => width,
            Err(err) => return formatter.handle_error(err),
        };
        let mut ellipsis_recorder;
        let recorded_ellipsis = if let Some(ellipsis) = &ellipsis {
            let rewrap = formatter.rewrap_fn();
            ellipsis_recorder = FormatRecorder::new(formatter.maybe_color());
            ellipsis.format(&mut rewrap(&mut ellipsis_recorder))?;
            &ellipsis_recorder
        } else {
            &default_ellipsis
        };
        write_truncated(formatter.as_mut(), recorded, recorded_ellipsis, width)?;
        Ok(())
    });
    Box::new(template)
}

fn new_replace_template<'a, W>(
    content: Box<dyn Template + 'a>,
    regex: regex::bytes::Regex,
    captures_placeholder: PropertyPlaceholder<RegexCaptures>,
    write_replacement_content: W,
) -> Box<dyn Template + 'a>
where
    W: Fn(&mut TemplateFormatter) -> io::Result<()> + 'a,
{
    // Build named capture group map once from the regex.
    let names_map: HashMap<String, usize> = regex
        .capture_names()
        .enumerate()
        .filter_map(|(i, name)| name.map(|n| (n.to_string(), i)))
        .collect();

    let template = ReformatTemplate::new(content, move |formatter, recorded| {
        let data = recorded.data();

        let mut recorded_replacements = vec![];
        let mut content_ranges = vec![];

        for captures in regex.captures_iter(data) {
            let full_match = captures.get(0).expect("capture group 0 is always present");
            content_ranges.push(full_match.range());

            let capture_ranges = captures
                .iter()
                .map(|m| m.map(|m| m.range()).unwrap_or_default())
                .collect_vec();

            captures_placeholder.with_value(
                RegexCaptures::new(data.to_vec(), capture_ranges, names_map.clone()),
                || -> io::Result<()> {
                    let mut recorder = FormatRecorder::new(formatter.maybe_color());
                    let rewrap = formatter.rewrap_fn();
                    write_replacement_content(&mut rewrap(&mut recorder))?;
                    recorded_replacements.push(recorder);
                    Ok(())
                },
            )?;
        }

        write_replaced(
            formatter.as_mut(),
            recorded,
            &content_ranges,
            |formatter, index| recorded_replacements[index].replay(formatter),
        )
    });

    Box::new(template)
}

/// Builds intermediate expression tree from AST nodes.
pub fn build_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<Expression<'a>> {
    catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        node,
        |diagnostics, build_ctx, node| {
            match &node.kind {
                ExpressionKind::Identifier(name) => {
                    if let Some(make) = build_ctx.local_variables.get(name) {
                        Ok(make())
                    } else if *name == "self" {
                        // "self" is a special variable, so don't label it.
                        let make = build_ctx.self_variable;
                        Ok(Expression::unlabeled(make()))
                    } else {
                        let property =
                            build_keyword(language, diagnostics, build_ctx, name, node.span)
                                .map_err(|err| {
                                    if matches!(
                                        err.kind(),
                                        TemplateParseErrorKind::NoSuchKeyword { .. }
                                    ) && build_ctx.has_outer_local(name)
                                    {
                                        TemplateParseError::expression(
                                            format!(
                                                "Keyword `{name}` doesn't exist (cannot reference \
                                                 outer lambda parameter `{name}` inside alias)"
                                            ),
                                            node.span,
                                        )
                                    } else {
                                        err.extend_keyword_candidates(itertools::chain(
                                            build_ctx.local_variables.keys().copied(),
                                            ["self"],
                                        ))
                                    }
                                })?;
                        Ok(Expression::with_label(property, *name))
                    }
                }
                ExpressionKind::Boolean(value) => {
                    let property = Literal(*value).into_dyn_wrapped();
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::Integer(value) => {
                    let property = Literal(*value).into_dyn_wrapped();
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::String(value) => {
                    let property = Literal(value.clone()).into_dyn_wrapped();
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::Pattern(_) => Err(TemplateParseError::expression(
                    "String patterns may not be used as expression values",
                    node.span,
                )),
                ExpressionKind::Unary(op, arg_node) => {
                    let property =
                        build_unary_operation(language, diagnostics, build_ctx, *op, arg_node)?;
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::Binary(op, lhs_node, rhs_node) => {
                    let property = build_binary_operation(
                        language,
                        diagnostics,
                        build_ctx,
                        *op,
                        lhs_node,
                        rhs_node,
                        node.span,
                    )?;
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::Concat(nodes) => {
                    let templates = nodes
                        .iter()
                        .map(|node| {
                            expect_template_expression(language, diagnostics, build_ctx, node)
                        })
                        .try_collect()?;
                    let property =
                        TemplatePropertyKind::wrap_template(Box::new(ConcatTemplate(templates)));
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::FunctionCall(function) => {
                    let table = language.symbol_table();
                    let property =
                        table.build_function(language, diagnostics, build_ctx, function)?;
                    Ok(Expression::unlabeled(property))
                }
                ExpressionKind::MethodCall(method) => {
                    let table = language.symbol_table();
                    let mut expression =
                        build_expression(language, diagnostics, build_ctx, &method.object)?;
                    expression.property = table.build_method(
                        language,
                        diagnostics,
                        build_ctx,
                        expression.property,
                        &method.function,
                    )?;
                    expression.labels.push(method.function.name.to_owned());
                    Ok(expression)
                }
                ExpressionKind::Lambda(_) => Err(TemplateParseError::expression(
                    "Lambda cannot be defined here",
                    node.span,
                )),
                ExpressionKind::Map(_) => Err(TemplateParseError::expression(
                    "Map cannot be defined here",
                    node.span,
                )),
                ExpressionKind::AliasExpanded(..) => unreachable!(),
            }
        },
    )
}

/// Builds template evaluation tree from AST nodes, with fresh build context.
pub fn build<'a, C, L>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    node: &ExpressionNode,
) -> TemplateParseResult<TemplateRenderer<'a, C>>
where
    C: Clone + TemplateValue,
    L: TemplateLanguage<'a> + ?Sized,
{
    let self_placeholder = PropertyPlaceholder::new();
    let build_ctx = BuildContext {
        local_variables: HashMap::new(),
        caller_locals: Vec::new(),
        self_variable: &|| self_placeholder.clone().into_dyn_wrapped(),
    };
    let template = expect_template_expression(language, diagnostics, &build_ctx, node)?;
    Ok(TemplateRenderer::new(template, self_placeholder))
}

/// Parses text, expands aliases, then builds template evaluation tree.
pub fn parse<'a, C, L>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    template_text: &str,
    aliases_map: &TemplateAliasesMap,
) -> TemplateParseResult<TemplateRenderer<'a, C>>
where
    C: Clone + TemplateValue,
    L: TemplateLanguage<'a> + ?Sized,
{
    let node = template_parser::parse(template_text, aliases_map)?;
    build(language, diagnostics, &node).map_err(|err| err.extend_alias_candidates(aliases_map))
}

pub fn expect_boolean_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, bool>> {
    expect_expression_of_type(
        language,
        diagnostics,
        build_ctx,
        node,
        "Boolean",
        |expression| expression.try_into_boolean(language.type_registry()),
    )
}

pub fn expect_integer_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, i64>> {
    expect_expression_of_type(
        language,
        diagnostics,
        build_ctx,
        node,
        "Integer",
        |expression| expression.try_into_integer(language.type_registry()),
    )
}

/// If the given expression `node` is of `Integer` type, converts it to `isize`.
pub fn expect_isize_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, isize>> {
    let i64_property = expect_integer_expression(language, diagnostics, build_ctx, node)?;
    let isize_property = i64_property.and_then(|v| {
        isize::try_from(v).map_err(|_| {
            TemplatePropertyError("out of range integral type conversion attempted".into())
        })
    });
    Ok(isize_property.into_dyn())
}

/// If the given expression `node` is of `Integer` type, converts it to `usize`.
pub fn expect_usize_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, usize>> {
    let i64_property = expect_integer_expression(language, diagnostics, build_ctx, node)?;
    let usize_property = i64_property.and_then(|v| {
        usize::try_from(v).map_err(|_| {
            TemplatePropertyError("out of range integral type conversion attempted".into())
        })
    });
    Ok(usize_property.into_dyn())
}

pub fn expect_byte_stringify_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, BString>> {
    // Since any formattable type can be converted to a string property, the
    // expected type is not a ByteString.
    expect_expression_of_type(
        language,
        diagnostics,
        build_ctx,
        node,
        "ByteStringify",
        |expression| expression.try_into_byte_stringify(language.type_registry()),
    )
}

pub fn expect_stringify_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, String>> {
    // Since any formattable type can be converted to a string property, the
    // expected type is not a String.
    expect_expression_of_type(
        language,
        diagnostics,
        build_ctx,
        node,
        "Stringify",
        |expression| expression.try_into_stringify(language.type_registry()),
    )
}

pub fn expect_timestamp_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedTemplateProperty<'a, Timestamp>> {
    expect_expression_of_type(
        language,
        diagnostics,
        build_ctx,
        node,
        "Timestamp",
        |expression| expression.try_into_timestamp(language.type_registry()),
    )
}

pub fn expect_serialize_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<BoxedSerializeProperty<'a>> {
    catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        node,
        |diagnostics, build_ctx, node| match &node.kind {
            ExpressionKind::Map(entries) => {
                let entries = entries
                    .iter()
                    .map(|(key_node, value_node)| -> TemplateParseResult<_> {
                        let key = expect_serialize_expression(
                            language,
                            diagnostics,
                            build_ctx,
                            key_node,
                        )?;
                        let value = expect_serialize_expression(
                            language,
                            diagnostics,
                            build_ctx,
                            value_node,
                        )?;
                        Ok((key, value))
                    })
                    .try_collect()?;
                Ok(SerializeMapProperty::new(entries).into_serialize())
            }
            _ => {
                let expression = build_expression(language, diagnostics, build_ctx, node)?;
                let actual_type = expression.type_name(language.type_registry());
                expression
                    .try_into_serialize(language.type_registry())
                    .ok_or_else(|| {
                        TemplateParseError::expected_type("Serialize", actual_type, node.span)
                    })
            }
        },
    )
}

pub fn expect_template_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<Box<dyn Template + 'a>> {
    expect_expression_of_type(
        language,
        diagnostics,
        build_ctx,
        node,
        "Template",
        |expression| expression.try_into_template(language.type_registry()),
    )
}

fn expect_value_wrapper_expression<'a, L: TemplateLanguage<'a> + ?Sized>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
) -> TemplateParseResult<MaybeLegacyExpression<'a>> {
    catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        node,
        |diagnostics, build_ctx, node| {
            let expression = build_expression(language, diagnostics, build_ctx, node)?;
            Ok(expression.into_value_wrapper())
        },
    )
}

fn expect_expression_of_type<'a, L: TemplateLanguage<'a> + ?Sized, T>(
    language: &L,
    diagnostics: &mut TemplateDiagnostics,
    build_ctx: &BuildContext<'a, '_>,
    node: &ExpressionNode,
    expected_type: &str,
    f: impl FnOnce(Expression<'a>) -> Option<T>,
) -> TemplateParseResult<T> {
    catch_aliases_with_ctx(
        diagnostics,
        build_ctx,
        node,
        |diagnostics, build_ctx, node| {
            let expression = build_expression(language, diagnostics, build_ctx, node)?;
            let actual_type = expression.type_name(language.type_registry());
            f(expression).ok_or_else(|| {
                TemplateParseError::expected_type(expected_type, actual_type, node.span)
            })
        },
    )
}

fn expect_legacy_template<'a>(
    expression: Expression<'a>,
    registry: &Rc<TemplateTypeRegistry>,
    span: pest::Span<'_>,
) -> TemplateParseResult<Box<dyn Template + 'a>> {
    let actual_type = expression.type_name(registry);
    expression
        .try_into_template(registry)
        .ok_or_else(|| TemplateParseError::expected_type("Template", actual_type, span))
}

#[cfg(test)]
mod tests {
    use std::path::Component;

    use jj_lib::backend::MillisSinceEpoch;
    use jj_lib::config::ConfigValue;
    use jj_lib::config::StackedConfig;

    use super::*;
    use crate::formatter;
    use crate::formatter::ColorFormatter;

    struct TestTemplateLanguage {
        settings: UserSettings,
        current_dir: PathBuf,
        type_registry: Rc<TemplateTypeRegistry>,
        symbol_table: TemplateSymbolTable<'static, Self>,
    }

    impl TemplateLanguage<'static> for TestTemplateLanguage {
        fn settings(&self) -> &UserSettings {
            &self.settings
        }

        fn current_dir(&self) -> &Path {
            &self.current_dir
        }

        fn type_registry(&self) -> &Rc<TemplateTypeRegistry> {
            &self.type_registry
        }

        fn symbol_table(&self) -> &TemplateSymbolTable<'static, Self> {
            &self.symbol_table
        }
    }

    #[derive(Clone, Debug, serde::Serialize)]
    struct Context;

    impl OpaqueTemplateValue for Context {}

    #[derive(Clone)]
    enum TestKeywordValue {
        Static(TemplateValueRepr),
        Dynamic(TemplateValueRepr),
        Error(&'static str),
    }

    /// Helper to set up template evaluation environment.
    struct TestTemplateEnv {
        settings: UserSettings,
        current_dir: PathBuf,
        keywords: HashMap<&'static str, (TemplateValueType, TestKeywordValue)>,
        aliases_map: TemplateAliasesMap,
        color_rules: Vec<(Vec<String>, formatter::Style)>,
    }

    impl TestTemplateEnv {
        fn new() -> Self {
            Self::with_config(StackedConfig::with_defaults())
        }

        fn with_config(config: StackedConfig) -> Self {
            Self::with_config_and_current_dir(config, default_current_dir())
        }

        fn with_config_and_current_dir(config: StackedConfig, current_dir: PathBuf) -> Self {
            Self {
                settings: testutils::user_settings_from_config(config),
                current_dir,
                keywords: HashMap::new(),
                aliases_map: TemplateAliasesMap::new(),
                color_rules: Vec::new(),
            }
        }
    }

    fn default_current_dir() -> PathBuf {
        PathBuf::from(Component::RootDir.as_os_str()).join("cwd")
    }

    impl TestTemplateEnv {
        fn add_literal<O: TemplateValue>(&mut self, name: &'static str, value: O) {
            let value = TestKeywordValue::Static(value.into_repr());
            self.keywords.insert(name, (O::value_type(), value));
        }

        /// Like `add_literal`, but the value depends on the `self` context
        /// property, making it not statically extractable.
        fn add_dynamic_literal<O: TemplateValue>(&mut self, name: &'static str, value: O) {
            let value = TestKeywordValue::Dynamic(value.into_repr());
            self.keywords.insert(name, (O::value_type(), value));
        }

        fn add_error<O: TemplateValue>(&mut self, name: &'static str, message: &'static str) {
            let value = TestKeywordValue::Error(message);
            self.keywords.insert(name, (O::value_type(), value));
        }

        fn language(&self) -> TestTemplateLanguage {
            let mut type_registry = new_core_type_registry();
            type_registry.register::<Context>("Context").serializable();
            let mut symbol_table = TemplateSymbolTable::builtin();
            let mut methods = symbol_table.register_methods::<Context>();
            for (name, (ty, value)) in &self.keywords {
                let ty = ty.clone();
                let value = value.clone();
                methods.insert(
                    name,
                    move |_language, _diagnostics, _build_ctx, self_property, function| {
                        function.expect_no_arguments()?;
                        let ty_spec = TemplateValueTypeSpec::Type(ty.clone());
                        let property = match value.clone() {
                            TestKeywordValue::Static(repr) => Literal(repr).into_dyn(),
                            TestKeywordValue::Dynamic(repr) => {
                                self_property.map(move |_| repr.clone()).into_dyn()
                            }
                            TestKeywordValue::Error(message) => Literal(())
                                .and_then(move |()| -> Result<TemplateValueRepr, _> {
                                    Err(TemplatePropertyError(message.into()))
                                })
                                .into_dyn(),
                        };
                        let value = ValueProperty { ty_spec, property };
                        Ok(TemplatePropertyKind::Value(value))
                    },
                );
            }
            TestTemplateLanguage {
                settings: self.settings.clone(),
                current_dir: self.current_dir.clone(),
                type_registry: Rc::new(type_registry),
                symbol_table,
            }
        }

        fn add_alias(&mut self, decl: impl AsRef<str>, defn: impl Into<String>) {
            self.aliases_map.insert(decl, defn, None).unwrap();
        }

        fn add_color(&mut self, label: &str, fg: crossterm::style::Color) {
            let labels = label.split_whitespace().map(|s| s.to_owned()).collect();
            let style = formatter::Style {
                fg: Some(fg),
                ..Default::default()
            };
            self.color_rules.push((labels, style));
        }

        fn parse(&self, template: &str) -> TemplateParseResult<TemplateRenderer<'static, Context>> {
            parse(
                &self.language(),
                &mut TemplateDiagnostics::new(),
                template,
                &self.aliases_map,
            )
        }

        #[track_caller]
        fn parse_err(&self, template: &str) -> String {
            let err = self
                .parse(template)
                .err()
                .expect("Got unexpected successful template rendering");

            iter::successors(Some(&err as &dyn std::error::Error), |e| e.source()).join("\n")
        }

        #[track_caller]
        fn parse_err_kind(&self, template: &str) -> TemplateParseErrorKind {
            self.parse(template)
                .err()
                .expect("Got unexpected successful template rendering")
                .kind()
                .clone()
        }

        #[track_caller]
        fn render_ok(&self, template: &str) -> BString {
            self.render_color_impl(template, false)
        }

        #[track_caller]
        fn render_labels(&self, template: &str) -> BString {
            self.render_color_impl(template, true)
        }

        #[track_caller]
        fn render_color_impl(&self, template: &str, debug: bool) -> BString {
            let template = self.parse(template).unwrap();
            let mut output = Vec::new();
            let mut formatter =
                ColorFormatter::new(&mut output, self.color_rules.clone().into(), debug);
            template.format(&Context, &mut formatter).unwrap();
            drop(formatter);
            output.into()
        }

        #[track_caller]
        fn render_plain(&self, template: &str) -> BString {
            let template = self.parse(template).unwrap();
            template.format_plain_text(&Context).into()
        }
    }

    fn new_config_value<T>(value: T) -> ConfigValueWrapper
    where
        T: Into<ConfigValue>,
    {
        ConfigValueWrapper::new(value.into())
    }

    fn new_config_array<I, V>(values: I) -> ConfigValueWrapper
    where
        I: IntoIterator<Item = V>,
        V: Into<ConfigValue>,
    {
        ConfigValueWrapper::new(values.into_iter().collect())
    }

    fn new_config_table<I, K, V>(values: I) -> ConfigValueWrapper
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<toml_edit::Key>,
        V: Into<ConfigValue>,
    {
        ConfigValueWrapper::new(values.into_iter().collect())
    }

    fn new_signature(name: &str, email: &str) -> Signature {
        Signature {
            name: name.to_owned(),
            email: email.to_owned(),
            timestamp: new_timestamp(0, 0),
        }
    }

    fn new_timestamp(msec: i64, tz_offset: i32) -> Timestamp {
        Timestamp {
            timestamp: MillisSinceEpoch(msec),
            tz_offset,
        }
    }

    #[test]
    fn test_parsed_tree() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("divergent", false);
        env.add_literal("empty", true);
        env.add_literal("hello", "Hello".to_owned());

        // Empty
        insta::assert_snapshot!(env.render_ok(r#"  "#), @"");

        // Single term with whitespace
        insta::assert_snapshot!(env.render_ok(r#"  hello.upper()  "#), @"HELLO");

        // Multiple terms
        insta::assert_snapshot!(env.render_ok(r#"  hello.upper()  ++ true "#), @"HELLOtrue");

        // Parenthesized single term
        insta::assert_snapshot!(env.render_ok(r#"(hello.upper())"#), @"HELLO");

        // Parenthesized multiple terms and concatenation
        insta::assert_snapshot!(env.render_ok(r#"(hello.upper() ++ " ") ++ empty"#), @"HELLO true");

        // Parenthesized "if" condition
        insta::assert_snapshot!(env.render_ok(r#"if((divergent), "t", "f")"#), @"f");

        // Parenthesized method chaining
        insta::assert_snapshot!(env.render_ok(r#"(hello).upper()"#), @"HELLO");

        // Multi-line method chaining
        insta::assert_snapshot!(env.render_ok("hello\n  .upper()"), @"HELLO");
    }

    #[test]
    fn test_parse_error() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("description", "".to_owned());
        env.add_literal("empty", true);
        env.add_literal("none_i64", None::<i64>);

        insta::assert_snapshot!(env.parse_err(r#"foo bar"#), @"
         --> 1:5
          |
        1 | foo bar
          |     ^---
          |
          = expected <EOI>, `++`, `||`, `&&`, `==`, `!=`, `>=`, `>`, `<=`, `<`, `+`, `-`, `*`, `/`, `%`, or `.`
        ");
        insta::assert_snapshot!(env.parse_err("1 +"), @"
         --> 1:4
          |
        1 | 1 +
          |    ^---
          |
          = expected `!`, `-`, or <primary>
        ");
        insta::assert_snapshot!(env.parse_err("self.timestamp"), @"
         --> 1:6
          |
        1 | self.timestamp
          |      ^---
          |
          = expected <function>
        ");

        insta::assert_snapshot!(env.parse_err(r#"foo"#), @"
         --> 1:1
          |
        1 | foo
          | ^-^
          |
          = Keyword `foo` doesn't exist
        ");

        insta::assert_snapshot!(env.parse_err(r#"foo()"#), @"
         --> 1:1
          |
        1 | foo()
          | ^-^
          |
          = Function `foo` doesn't exist
        ");
        insta::assert_snapshot!(env.parse_err(r#"false()"#), @"
         --> 1:1
          |
        1 | false()
          | ^---^
          |
          = Expected identifier
        ");

        insta::assert_snapshot!(env.parse_err(r#"!foo"#), @"
         --> 1:2
          |
        1 | !foo
          |  ^-^
          |
          = Keyword `foo` doesn't exist
        ");
        insta::assert_snapshot!(env.parse_err(r#"true && 123"#), @"
         --> 1:9
          |
        1 | true && 123
          |         ^-^
          |
          = Expected expression of type `Boolean`, but actual type is `Integer`
        ");
        insta::assert_snapshot!(env.parse_err(r#"true == 1"#), @"
         --> 1:1
          |
        1 | true == 1
          | ^-------^
          |
          = Cannot compare expressions of type `Boolean` and `Integer`
        ");
        insta::assert_snapshot!(env.parse_err(r#"true != 'a'"#), @"
         --> 1:1
          |
        1 | true != 'a'
          | ^---------^
          |
          = Cannot compare expressions of type `Boolean` and `String`
        ");
        insta::assert_snapshot!(env.parse_err(r#"1 == true"#), @"
         --> 1:1
          |
        1 | 1 == true
          | ^-------^
          |
          = Cannot compare expressions of type `Integer` and `Boolean`
        ");
        insta::assert_snapshot!(env.parse_err(r#"1 != 'a'"#), @"
         --> 1:1
          |
        1 | 1 != 'a'
          | ^------^
          |
          = Cannot compare expressions of type `Integer` and `String`
        ");
        insta::assert_snapshot!(env.parse_err(r#"'a' == true"#), @"
         --> 1:1
          |
        1 | 'a' == true
          | ^---------^
          |
          = Cannot compare expressions of type `String` and `Boolean`
        ");
        insta::assert_snapshot!(env.parse_err(r#"'a' != 1"#), @"
         --> 1:1
          |
        1 | 'a' != 1
          | ^------^
          |
          = Cannot compare expressions of type `String` and `Integer`
        ");
        insta::assert_snapshot!(env.parse_err(r#"'a' == label("", "")"#), @r#"
         --> 1:1
          |
        1 | 'a' == label("", "")
          | ^------------------^
          |
          = Cannot compare expressions of type `String` and `Template`
        "#);
        insta::assert_snapshot!(env.parse_err(r#"'a' > 1"#), @"
         --> 1:1
          |
        1 | 'a' > 1
          | ^-----^
          |
          = Cannot compare expressions of type `String` and `Integer`
        ");

        insta::assert_snapshot!(env.parse_err(r#"description.first_line().foo()"#), @"
         --> 1:26
          |
        1 | description.first_line().foo()
          |                          ^-^
          |
          = Method `foo` doesn't exist for type `String`
        ");

        insta::assert_snapshot!(env.parse_err(r#"10000000000000000000"#), @"
         --> 1:1
          |
        1 | 10000000000000000000
          | ^------------------^
          |
          = Invalid integer literal
        number too large to fit in target type
        ");
        insta::assert_snapshot!(env.parse_err(r#"42.foo()"#), @"
         --> 1:4
          |
        1 | 42.foo()
          |    ^-^
          |
          = Method `foo` doesn't exist for type `Integer`
        ");
        insta::assert_snapshot!(env.parse_err(r#"none_i64.foo()"#), @"
         --> 1:10
          |
        1 | none_i64.foo()
          |          ^-^
          |
          = Method `foo` doesn't exist for type `Integer`
        ");
        insta::assert_snapshot!(env.parse_err(r#"(-empty)"#), @"
         --> 1:3
          |
        1 | (-empty)
          |   ^---^
          |
          = Expected expression of type `Integer`, but actual type is `Boolean`
        ");

        insta::assert_snapshot!(env.parse_err(r#"("foo" ++ "bar").baz()"#), @r#"
         --> 1:18
          |
        1 | ("foo" ++ "bar").baz()
          |                  ^-^
          |
          = Method `baz` doesn't exist for type `Template`
        "#);

        insta::assert_snapshot!(env.parse_err(r#"description.contains()"#), @"
         --> 1:22
          |
        1 | description.contains()
          |                      ^
          |
          = Function `contains`: Expected 1 arguments
        ");

        insta::assert_snapshot!(env.parse_err(r#"description.first_line("foo")"#), @r#"
         --> 1:24
          |
        1 | description.first_line("foo")
          |                        ^---^
          |
          = Function `first_line`: Expected 0 arguments
        "#);

        insta::assert_snapshot!(env.parse_err(r#"label()"#), @"
         --> 1:7
          |
        1 | label()
          |       ^
          |
          = Function `label`: Expected 2 arguments
        ");
        insta::assert_snapshot!(env.parse_err(r#"label("foo", "bar", "baz")"#), @r#"
         --> 1:7
          |
        1 | label("foo", "bar", "baz")
          |       ^-----------------^
          |
          = Function `label`: Expected 2 arguments
        "#);

        insta::assert_snapshot!(env.parse_err(r#"if()"#), @"
         --> 1:4
          |
        1 | if()
          |    ^
          |
          = Function `if`: Expected 2 to 3 arguments
        ");
        insta::assert_snapshot!(env.parse_err(r#"if("foo", "bar", "baz", "quux")"#), @r#"
         --> 1:4
          |
        1 | if("foo", "bar", "baz", "quux")
          |    ^-------------------------^
          |
          = Function `if`: Expected 2 to 3 arguments
        "#);

        insta::assert_snapshot!(env.parse_err(r#"pad_start("foo", fill_char = "bar", "baz")"#), @r#"
         --> 1:37
          |
        1 | pad_start("foo", fill_char = "bar", "baz")
          |                                     ^---^
          |
          = Function `pad_start`: Positional argument follows keyword argument
        "#);

        insta::assert_snapshot!(env.parse_err(r#"if(label("foo", "bar"), "baz")"#), @r#"
         --> 1:4
          |
        1 | if(label("foo", "bar"), "baz")
          |    ^-----------------^
          |
          = Expected expression of type `Boolean`, but actual type is `Template`
        "#);

        insta::assert_snapshot!(env.parse_err(r#"|x| description"#), @"
         --> 1:1
          |
        1 | |x| description
          | ^-------------^
          |
          = Lambda cannot be defined here
        ");
    }

    #[test]
    fn test_self_keyword() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("say_hello", "Hello".to_owned());

        insta::assert_snapshot!(env.render_ok(r#"self.say_hello()"#), @"Hello");
        insta::assert_snapshot!(env.parse_err(r#"self"#), @"
         --> 1:1
          |
        1 | self
          | ^--^
          |
          = Expected expression of type `Template`, but actual type is `Context`
        ");
    }

    #[test]
    fn test_boolean_cast() {
        let mut env = TestTemplateEnv::new();

        env.add_literal("empty_bstr", BString::from(""));
        env.add_literal("nonempty_bstr", BString::from("a"));
        insta::assert_snapshot!(env.render_ok("if(empty_bstr, true, false)"), @"false");
        insta::assert_snapshot!(env.render_ok("if(nonempty_bstr, true, false)"), @"true");

        env.add_literal::<Vec<BString>>("empty_bstr_list", vec![]);
        env.add_literal("nonempty_bstr_list", vec![BString::from("")]);
        insta::assert_snapshot!(env.render_ok("if(empty_bstr_list, true, false)"), @"false");
        insta::assert_snapshot!(env.render_ok("if(nonempty_bstr_list, true, false)"), @"true");

        insta::assert_snapshot!(env.render_ok(r#"if("", true, false)"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"if("a", true, false)"#), @"true");

        env.add_literal::<Vec<String>>("sl0", vec![]);
        env.add_literal("sl1", vec!["".to_owned()]);
        insta::assert_snapshot!(env.render_ok(r#"if(sl0, true, false)"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"if(sl1, true, false)"#), @"true");

        env.add_literal("fs_path", PathBuf::from("/repo/workspace"));
        insta::assert_snapshot!(env.parse_err(r#"if(fs_path, true, false)"#), @"
         --> 1:4
          |
        1 | if(fs_path, true, false)
          |    ^-----^
          |
          = Expected expression of type `Boolean`, but actual type is `FsPath`
        ");

        env.add_literal("none_fs_path", None::<PathBuf>);
        env.add_literal("some_fs_path", Some(PathBuf::from("/repo/workspace")));
        insta::assert_snapshot!(env.render_ok(r#"if(none_fs_path, true, false)"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"if(some_fs_path, true, false)"#), @"true");

        // No implicit cast of integer
        insta::assert_snapshot!(env.parse_err(r#"if(0, true, false)"#), @"
         --> 1:4
          |
        1 | if(0, true, false)
          |    ^
          |
          = Expected expression of type `Boolean`, but actual type is `Integer`
        ");

        // Optional integer can be converted to boolean, and Some(0) is truthy.
        env.add_literal("none_i64", None::<i64>);
        env.add_literal("some_i64", Some(0));
        insta::assert_snapshot!(env.render_ok(r#"if(none_i64, true, false)"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"if(some_i64, true, false)"#), @"true");

        // Property errors do not evaluate
        insta::assert_snapshot!(
            env.render_ok("if(-none_i64 == 1, true, false)"),
            @"<Error: No value set to Option<Integer>>"
        );

        insta::assert_snapshot!(env.parse_err(r#"if(label("", ""), true, false)"#), @r#"
         --> 1:4
          |
        1 | if(label("", ""), true, false)
          |    ^-----------^
          |
          = Expected expression of type `Boolean`, but actual type is `Template`
        "#);
        insta::assert_snapshot!(env.parse_err(r#"if(sl0.map(|x| x), true, false)"#), @"
         --> 1:4
          |
        1 | if(sl0.map(|x| x), true, false)
          |    ^------------^
          |
          = Expected expression of type `Boolean`, but actual type is `AnyList`
        ");

        env.add_literal("empty_email", Email("".to_owned()));
        env.add_literal("nonempty_email", Email("local@domain".to_owned()));
        insta::assert_snapshot!(env.render_ok(r#"if(empty_email, true, false)"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"if(nonempty_email, true, false)"#), @"true");

        // even boolean config values must be extracted
        env.add_literal("config_bool", new_config_value(true));
        insta::assert_snapshot!(env.parse_err("if(config_bool, true, false)"), @"
         --> 1:4
          |
        1 | if(config_bool, true, false)
          |    ^---------^
          |
          = Expected expression of type `Boolean`, but actual type is `ConfigValue`
        ");

        // misc uncastable types
        env.add_literal(
            "signature",
            new_signature("Test User", "test.user@example.com"),
        );
        env.add_literal("size_hint", (5, None));
        env.add_literal("timestamp", new_timestamp(0, 0));
        env.add_literal(
            "timestamp_range",
            TimestampRange {
                start: new_timestamp(0, 0),
                end: new_timestamp(0, 0),
            },
        );
        assert_matches!(
            env.parse_err_kind("if(signature, true, false)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(size_hint, true, false)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(timestamp, true, false)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(timestamp_range, true, false)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(if(true, true), true, false)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(sl0.map(|s| s), true, false)"),
            TemplateParseErrorKind::Expression(_)
        );
    }

    #[test]
    fn test_arithmetic_operation() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("none_i64", None::<i64>);
        env.add_literal("some_i64", Some(1));
        env.add_literal("i64_min", i64::MIN);
        env.add_literal("i64_max", i64::MAX);

        insta::assert_snapshot!(env.render_ok(r#"-1"#), @"-1");
        insta::assert_snapshot!(env.render_ok(r#"--2"#), @"2");
        insta::assert_snapshot!(env.render_ok(r#"-(3)"#), @"-3");
        insta::assert_snapshot!(env.render_ok(r#"1 + 2"#), @"3");
        insta::assert_snapshot!(env.render_ok(r#"2 * 3"#), @"6");
        insta::assert_snapshot!(env.render_ok(r#"1 + 2 * 3"#), @"7");
        insta::assert_snapshot!(env.render_ok(r#"4 / 2"#), @"2");
        insta::assert_snapshot!(env.render_ok(r#"5 / 2"#), @"2");
        insta::assert_snapshot!(env.render_ok(r#"5 % 2"#), @"1");

        // Since methods of the contained value can be invoked, it makes sense
        // to apply operators to optional integers as well.
        insta::assert_snapshot!(env.render_ok(r#"-none_i64"#), @"<Error: No value set to Option<Integer>>");
        insta::assert_snapshot!(env.render_ok(r#"-some_i64"#), @"-1");
        insta::assert_snapshot!(env.render_ok(r#"some_i64 + some_i64"#), @"2");
        insta::assert_snapshot!(env.render_ok(r#"some_i64 + none_i64"#), @"<Error: No value set to Option<Integer>>");
        insta::assert_snapshot!(env.render_ok(r#"none_i64 + some_i64"#), @"<Error: No value set to Option<Integer>>");
        insta::assert_snapshot!(env.render_ok(r#"none_i64 + none_i64"#), @"<Error: No value set to Option<Integer>>");

        // No panic on integer overflow.
        insta::assert_snapshot!(
            env.render_ok(r#"-i64_min"#),
            @"<Error: Attempt to negate with overflow>");
        insta::assert_snapshot!(
            env.render_ok(r#"i64_max + 1"#),
            @"<Error: Attempt to add with overflow>");
        insta::assert_snapshot!(
            env.render_ok(r#"i64_min - 1"#),
            @"<Error: Attempt to subtract with overflow>");
        insta::assert_snapshot!(
            env.render_ok(r#"i64_max * 2"#),
            @"<Error: Attempt to multiply with overflow>");
        insta::assert_snapshot!(
            env.render_ok(r#"i64_min / -1"#),
            @"<Error: Attempt to divide with overflow>");
        insta::assert_snapshot!(
            env.render_ok(r#"1 / 0"#),
            @"<Error: Attempt to divide by zero>");
        insta::assert_snapshot!(
            env.render_ok("i64_min % -1"),
            @"<Error: Attempt to divide with overflow>");
        insta::assert_snapshot!(
            env.render_ok(r#"1 % 0"#),
            @"<Error: Attempt to divide by zero>");
    }

    #[test]
    fn test_fs_path_methods() {
        let cwd = default_current_dir();
        let mut env = TestTemplateEnv::with_config_and_current_dir(
            StackedConfig::with_defaults(),
            cwd.clone(),
        );
        let path = cwd.join("workspace");
        env.add_literal("fs_path", path.clone());
        env.add_literal("none_fs_path", None::<PathBuf>);

        assert_eq!(
            env.render_ok("fs_path"),
            BString::from(path.to_str().unwrap())
        );
        assert_eq!(
            env.render_ok("fs_path.absolute()"),
            BString::from(path.to_str().unwrap())
        );
        assert_eq!(
            env.render_ok("fs_path.relative()"),
            BString::from("workspace")
        );
        assert_eq!(
            env.render_ok("fs_path.relative().absolute()"),
            BString::from(path.to_str().unwrap())
        );
        insta::assert_snapshot!(env.render_ok("json(fs_path.relative())"), @r#""workspace""#);
        insta::assert_snapshot!(
            env.render_ok("none_fs_path.relative()"),
            @"<Error: No value set to Option<FsPath>>"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_fs_path_methods_non_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::ffi::OsStringExt as _;

        let cwd = default_current_dir();
        let mut env = TestTemplateEnv::with_config_and_current_dir(
            StackedConfig::with_defaults(),
            cwd.clone(),
        );
        let mut path_bytes = cwd.as_os_str().as_bytes().to_vec();
        if !path_bytes.ends_with(b"/") {
            path_bytes.push(b'/');
        }
        path_bytes.extend(b"\x80workspace");
        let path = PathBuf::from(OsString::from_vec(path_bytes.clone()));
        env.add_literal("fs_path", path.clone());
        env.add_literal("some_fs_path", Some(path.clone()));

        // Direct rendering should preserve non-UTF-8 path bytes. This is the
        // path used by templates like `workspace_list`'s `root`.
        assert_eq!(
            env.render_ok("fs_path"),
            BString::from(path_bytes.as_slice()),
            "direct FsPath rendering should not require UTF-8"
        );
        assert_eq!(
            env.render_ok("some_fs_path"),
            BString::from(path_bytes.as_slice()),
            "direct Option<FsPath> rendering should not require UTF-8"
        );
        assert_eq!(
            env.render_ok("fs_path.absolute()"),
            BString::from(path_bytes.as_slice())
        );
        assert_eq!(
            env.render_ok("fs_path.relative()"),
            BString::from(b"\x80workspace".as_slice())
        );
        assert_eq!(
            env.render_ok("fs_path.relative().absolute()"),
            BString::from(path_bytes.as_slice())
        );
        insta::assert_snapshot!(
            env.render_ok("json(fs_path)"),
            @"<Error: path contains invalid UTF-8 characters>");
    }

    #[test]
    fn test_relational_operation() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("none_i64", None::<i64>);
        env.add_literal("some_i64_0", Some(0_i64));
        env.add_literal("some_i64_1", Some(1_i64));

        insta::assert_snapshot!(env.render_ok(r#"1 >= 1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"0 >= 1"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"2 > 1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"1 > 1"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"1 <= 1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"2 <= 1"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"0 < 1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"1 < 1"#), @"false");

        // none < some
        insta::assert_snapshot!(env.render_ok(r#"none_i64 < some_i64_0"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"some_i64_0 > some_i64_1"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"none_i64 < 0"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"1 > some_i64_0"#), @"true");

        // invalid comparisons
        assert_matches!(
            env.parse_err_kind("42 >= true"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("none_i64 >= true"),
            TemplateParseErrorKind::Expression(_)
        );

        // un-comparable types
        env.add_literal("str_list", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_literal("cfg_val", new_config_table([("foo", "bar")]));
        env.add_literal("some_cfg", Some(new_config_value(1)));
        env.add_literal("signature", new_signature("User", "user@example.com"));
        env.add_literal("email", Email("me@example.com".to_owned()));
        env.add_literal("size_hint", (10, None));
        env.add_literal("timestamp", new_timestamp(0, 0));
        env.add_literal(
            "timestamp_range",
            TimestampRange {
                start: new_timestamp(0, 0),
                end: new_timestamp(0, 0),
            },
        );
        assert_matches!(
            env.parse_err_kind("'a' >= 'a'"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("str_list >= str_list"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("true >= true"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("cfg_val >= cfg_val"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("some_cfg >= some_cfg"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("signature >= signature"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("email >= email"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("size_hint >= size_hint"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("timestamp >= timestamp"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("timestamp_range >= timestamp_range"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("label('', '') >= label('', '')"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(true, true) >= if(true, true)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("str_list.map(|s| s) >= str_list.map(|s| s)"),
            TemplateParseErrorKind::Expression(_)
        );
    }

    #[test]
    fn test_logical_operation() {
        let mut env = TestTemplateEnv::new();
        env.add_literal::<Option<i64>>("none_i64", None);
        env.add_literal("some_i64_0", Some(0_i64));
        env.add_literal("some_i64_1", Some(1_i64));
        env.add_literal("bstr1", BString::from("1"));
        env.add_literal("bstr2", BString::from("2"));
        env.add_literal("email1", Email("local-1@domain".to_owned()));
        env.add_literal("email2", Email("local-2@domain".to_owned()));

        insta::assert_snapshot!(env.render_ok(r#"!false"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"false || !false"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"false && true"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"true == true"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"true == false"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"true != true"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"true != false"#), @"true");

        insta::assert_snapshot!(env.render_ok(r#"1 == 1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"1 == 2"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"1 != 1"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"1 != 2"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"none_i64 == none_i64"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"some_i64_0 != some_i64_0"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"none_i64 == 0"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"some_i64_0 != 0"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"1 == some_i64_1"#), @"true");

        insta::assert_snapshot!(env.render_ok("bstr1 == bstr1"), @"true");
        insta::assert_snapshot!(env.render_ok("bstr1 == bstr2"), @"false");
        insta::assert_snapshot!(env.render_ok("bstr1 == '1'"), @"true");
        insta::assert_snapshot!(env.render_ok("'2' != bstr2"), @"false");

        insta::assert_snapshot!(env.render_ok(r#"'a' == 'a'"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"'a' == 'b'"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"'a' != 'a'"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"'a' != 'b'"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"email1 == email1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"email1 == email2"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"email1 == 'local-1@domain'"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"email1 != 'local-2@domain'"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"'local-1@domain' == email1"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#"'local-2@domain' != email1"#), @"true");

        insta::assert_snapshot!(env.render_ok(r#" !"" "#), @"true");
        insta::assert_snapshot!(env.render_ok(r#" "" || "a".lines() "#), @"true");

        // Short-circuiting
        env.add_error::<bool>("bad_bool", "Bad");
        insta::assert_snapshot!(env.render_ok(r#"false && bad_bool"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"true && bad_bool"#), @"<Error: Bad>");
        insta::assert_snapshot!(env.render_ok(r#"false || bad_bool"#), @"<Error: Bad>");
        insta::assert_snapshot!(env.render_ok(r#"true || bad_bool"#), @"true");

        // Invalid comparisons
        assert_matches!(
            env.parse_err_kind("some_i64_0 == '0'"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("email1 == 42"),
            TemplateParseErrorKind::Expression(_)
        );

        // Un-comparable types
        env.add_literal("str_list", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_literal("cfg_val", new_config_table([("foo", "bar")]));
        env.add_literal("some_cfg", Some(new_config_value(true)));
        env.add_literal("signature", new_signature("User", "user@example.com"));
        env.add_literal("size_hint", (10, None));
        env.add_literal("timestamp", new_timestamp(0, 0));
        env.add_literal(
            "timestamp_range",
            TimestampRange {
                start: new_timestamp(0, 0),
                end: new_timestamp(0, 0),
            },
        );
        assert_matches!(
            env.parse_err_kind("str_list == str_list"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("cfg_val == cfg_val"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("some_cfg == some_cfg"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("signature == signature"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("size_hint == size_hint"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("timestamp == timestamp"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("timestamp_range == timestamp_range"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("label('', '') == label('', '')"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("if(true, true) == if(true, true)"),
            TemplateParseErrorKind::Expression(_)
        );
        assert_matches!(
            env.parse_err_kind("str_list.map(|s| s) == str_list.map(|s| s)"),
            TemplateParseErrorKind::Expression(_)
        );
    }

    #[test]
    fn test_list_method() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("empty", true);
        env.add_literal("sep", "sep".to_owned());

        insta::assert_snapshot!(env.render_ok(r#""".lines().len()"#), @"0");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().len()"#), @"3");

        insta::assert_snapshot!(env.render_ok(r#""".lines().join("|")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().join("|")"#), @"a|b|c");
        // Null separator
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().join("\0")"#), @"a\0b\0c");
        // Keyword as separator
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().join(sep.upper())"#),
            @"aSEPbSEPc");

        insta::assert_snapshot!(
            env.render_ok(r#""a\nbb\nc".lines().filter(|s| s.len() == 1)"#),
            @"a c");

        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|s| s ++ s)"#),
            @"aa bb cc");

        // Test any() method
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().any(|s| s == "b")"#),
            @"true");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().any(|s| s == "d")"#),
            @"false");
        insta::assert_snapshot!(
            env.render_ok(r#""".lines().any(|s| s == "a")"#),
            @"false");
        // any() with more complex predicate
        insta::assert_snapshot!(
            env.render_ok(r#""ax\nbb\nc".lines().any(|s| s.contains("x"))"#),
            @"true");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nbb\nc".lines().any(|s| s.len() > 1)"#),
            @"true");

        // Test all() method
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().all(|s| s.len() == 1)"#),
            @"true");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nbb\nc".lines().all(|s| s.len() == 1)"#),
            @"false");
        // Empty list returns true for all()
        insta::assert_snapshot!(
            env.render_ok(r#""".lines().all(|s| s == "a")"#),
            @"true");
        // all() with more complex predicate
        insta::assert_snapshot!(
            env.render_ok(r#""ax\nbx\ncx".lines().all(|s| s.ends_with("x"))"#),
            @"true");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nbb\nc".lines().all(|s| s.len() < 3)"#),
            @"true");

        // Combining any/all with filter
        insta::assert_snapshot!(
            env.render_ok(r#""a\nbb\nccc".lines().filter(|s| s.len() > 1).any(|s| s == "bb")"#),
            @"true");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nbb\nccc".lines().filter(|s| s.len() > 1).all(|s| s.len() >= 2)"#),
            @"true");

        // Nested any/all operations
        insta::assert_snapshot!(
            env.render_ok(r#"if("a\nb".lines().any(|s| s == "a"), "found", "not found")"#),
            @"found");
        insta::assert_snapshot!(
            env.render_ok(r#"if("a\nb".lines().all(|s| s.len() == 1), "all single", "not all")"#),
            @"all single");

        // Global keyword in item template
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|s| s ++ empty)"#),
            @"atrue btrue ctrue");
        // Global keyword in item template shadowing 'self'
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|self| self ++ empty)"#),
            @"atrue btrue ctrue");
        // Override global keyword 'empty'
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|empty| empty)"#),
            @"a b c");
        // Nested map operations
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|s| "x\ny".lines().map(|t| s ++ t))"#),
            @"ax ay bx by cx cy");
        // Nested map/join operations
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|s| "x\ny".lines().map(|t| s ++ t).join(",")).join(";")"#),
            @"ax,ay;bx,by;cx,cy");
        // Nested string operations
        insta::assert_snapshot!(
            env.render_ok(r#""!  a\n!b\nc\n   end".remove_suffix("end").trim_end().lines().map(|s| s.remove_prefix("!").trim_start())"#),
            @"a b c");

        // Lambda expression in alias
        env.add_alias("identity", "|x| x");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().map(identity)"#), @"a b c");

        // Not a lambda expression
        insta::assert_snapshot!(env.parse_err(r#""a".lines().map(empty)"#), @r#"
         --> 1:17
          |
        1 | "a".lines().map(empty)
          |                 ^---^
          |
          = Expected lambda expression
        "#);
        // Bad lambda parameter count
        insta::assert_snapshot!(env.parse_err(r#""a".lines().map(|| "")"#), @r#"
         --> 1:18
          |
        1 | "a".lines().map(|| "")
          |                  ^
          |
          = Expected 1 lambda parameters
        "#);
        insta::assert_snapshot!(env.parse_err(r#""a".lines().map(|a, b| "")"#), @r#"
         --> 1:18
          |
        1 | "a".lines().map(|a, b| "")
          |                  ^--^
          |
          = Expected 1 lambda parameters
        "#);
        // Bad lambda output
        insta::assert_snapshot!(env.parse_err(r#""a".lines().filter(|s| s ++ "\n")"#), @r#"
         --> 1:24
          |
        1 | "a".lines().filter(|s| s ++ "\n")
          |                        ^-------^
          |
          = Expected expression of type `Boolean`, but actual type is `Template`
        "#);

        // Error in any() and all()
        insta::assert_snapshot!(env.parse_err(r#""a".lines().any(|s| s.len())"#), @r#"
         --> 1:21
          |
        1 | "a".lines().any(|s| s.len())
          |                     ^-----^
          |
          = Expected expression of type `Boolean`, but actual type is `Integer`
        "#);
        // Bad lambda output for all()
        insta::assert_snapshot!(env.parse_err(r#""a".lines().all(|s| s ++ "x")"#), @r#"
         --> 1:21
          |
        1 | "a".lines().all(|s| s ++ "x")
          |                     ^------^
          |
          = Expected expression of type `Boolean`, but actual type is `Template`
        "#);
        // Wrong parameter count for any()
        insta::assert_snapshot!(env.parse_err(r#""a".lines().any(|| true)"#), @r#"
         --> 1:18
          |
        1 | "a".lines().any(|| true)
          |                  ^
          |
          = Expected 1 lambda parameters
        "#);
        // Wrong parameter count for all()
        insta::assert_snapshot!(env.parse_err(r#""a".lines().all(|a, b| true)"#), @r#"
         --> 1:18
          |
        1 | "a".lines().all(|a, b| true)
          |                  ^--^
          |
          = Expected 1 lambda parameters
        "#);
        // Error in lambda expression
        insta::assert_snapshot!(env.parse_err(r#""a".lines().map(|s| s.unknown())"#), @r#"
         --> 1:23
          |
        1 | "a".lines().map(|s| s.unknown())
          |                       ^-----^
          |
          = Method `unknown` doesn't exist for type `String`
        "#);
        // Error in lambda alias
        env.add_alias("too_many_params", "|x, y| x");
        insta::assert_snapshot!(env.parse_err(r#""a".lines().map(too_many_params)"#), @r#"
         --> 1:17
          |
        1 | "a".lines().map(too_many_params)
          |                 ^-------------^
          |
          = In alias `too_many_params`
         --> 1:2
          |
        1 | |x, y| x
          |  ^--^
          |
          = Expected 1 lambda parameters
        "#);

        // List.first()
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().first()"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#""".lines().first()"#), @"");

        // List.last()
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().last()"#), @"c");
        insta::assert_snapshot!(env.render_ok(r#""".lines().last()"#), @"");

        // List.get(index)
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().get(0)"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().get(1)"#), @"b");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().get(2)"#), @"c");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().get(3)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""".lines().get(0)"#), @"");

        // List.reverse()
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().reverse().join("|")"#), @"c|b|a");
        insta::assert_snapshot!(env.render_ok(r#""".lines().reverse().join("|")"#), @"");

        // List.skip(count)
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().skip(0).join("|")"#), @"a|b|c");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().skip(1).join("|")"#), @"b|c");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().skip(2).join("|")"#), @"c");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().skip(3).join("|")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().skip(10).join("|")"#), @"");

        // List.take(count)
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().take(0).join("|")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().take(1).join("|")"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().take(2).join("|")"#), @"a|b");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().take(3).join("|")"#), @"a|b|c");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc".lines().take(10).join("|")"#), @"a|b|c");

        // Combining skip and take
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc\nd".lines().skip(1).take(2).join("|")"#), @"b|c");
    }

    #[test]
    fn test_byte_string_method() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("empty", BString::from(""));
        env.add_literal("foo", BString::from("foo"));
        env.add_literal("bar", BString::from("bar"));
        env.add_literal("foobar", BString::from("foobar"));
        env.add_literal("foo_ws", BString::from(" \n \r foo \t \r "));
        env.add_literal("foo_bar_nl", BString::from("foo\nbar\n"));
        env.add_literal("foo_bar_case", BString::from("foo BAR"));
        env.add_literal("odd", BString::from(b"\x80"));
        env.add_literal("odd_ws", BString::from(b" \x80 "));
        env.add_literal("odd_case", BString::from(b"A\x80z"));

        insta::assert_snapshot!(env.render_ok("empty.len()"), @"0");
        insta::assert_snapshot!(env.render_ok("foo.len()"), @"3");
        insta::assert_snapshot!(env.render_ok("odd.len()"), @"1");

        insta::assert_snapshot!(env.render_ok("foobar.contains(foo)"), @"true");
        insta::assert_snapshot!(env.render_ok("foo.contains(foobar)"), @"false");
        insta::assert_snapshot!(env.render_ok("foo.contains('foo')"), @"true");
        insta::assert_snapshot!(env.render_ok("odd_case.contains(odd)"), @"true");

        insta::assert_snapshot!(env.render_ok("foobar.match(regex:'[a-f]o+')"), @"foo");
        insta::assert_snapshot!(env.render_ok("foobar.match(regex:'^$')"), @"");
        insta::assert_snapshot!(env.render_ok("json(odd.match(regex:'(?-u:.)'))"), @"[128]");

        insta::assert_snapshot!(env.render_ok("foobar.starts_with(foo)"), @"true");
        insta::assert_snapshot!(env.render_ok("foobar.starts_with(bar)"), @"false");
        insta::assert_snapshot!(env.render_ok("foobar.starts_with('foo')"), @"true");
        insta::assert_snapshot!(env.render_ok("foobar.ends_with(foo)"), @"false");
        insta::assert_snapshot!(env.render_ok("foobar.ends_with(bar)"), @"true");
        insta::assert_snapshot!(env.render_ok("foobar.ends_with('foo')"), @"false");
        insta::assert_snapshot!(env.render_ok("odd_case.starts_with('A' ++ odd)"), @"true");
        insta::assert_snapshot!(env.render_ok("odd_case.ends_with(odd ++ 'z')"), @"true");

        insta::assert_snapshot!(env.render_ok("foobar.remove_prefix(foo)"), @"bar");
        insta::assert_snapshot!(env.render_ok("foobar.remove_prefix(bar)"), @"foobar");
        insta::assert_snapshot!(env.render_ok("foobar.remove_prefix('foo')"), @"bar");
        insta::assert_snapshot!(env.render_ok("foobar.remove_suffix(foo)"), @"foobar");
        insta::assert_snapshot!(env.render_ok("foobar.remove_suffix(bar)"), @"foo");
        insta::assert_snapshot!(env.render_ok("foobar.remove_suffix('foo')"), @"foobar");
        insta::assert_snapshot!(env.render_ok("json(odd_case.remove_prefix('A'))"), @"[128,122]");
        insta::assert_snapshot!(env.render_ok("json(odd_case.remove_prefix('A' ++ odd))"), @"[122]");
        insta::assert_snapshot!(env.render_ok("json(odd_case.remove_suffix('z'))"), @"[65,128]");
        insta::assert_snapshot!(env.render_ok("json(odd_case.remove_suffix(odd ++ 'z'))"), @"[65]");

        insta::assert_snapshot!(env.render_ok("'|' ++ foo_ws.trim() ++ '|'"), @"|foo|");
        insta::assert_snapshot!(env.render_ok("'|' ++ foo_ws.trim_start() ++ '|'"), @"|foo \t \r |");
        insta::assert_snapshot!(env.render_ok("'|' ++ foo_ws.trim_end() ++ '|'"), @"| \n \r foo|");
        insta::assert_snapshot!(env.render_ok("json(odd_ws.trim())"), @"[128]");
        insta::assert_snapshot!(env.render_ok("json(odd_ws.trim_start())"), @"[128,32]");
        insta::assert_snapshot!(env.render_ok("json(odd_ws.trim_end())"), @"[32,128]");

        insta::assert_snapshot!(env.render_ok("bar.substr(0)"), @"bar");
        insta::assert_snapshot!(env.render_ok("bar.substr(1)"), @"ar");
        insta::assert_snapshot!(env.render_ok("bar.substr(2)"), @"r");
        insta::assert_snapshot!(env.render_ok("bar.substr(3)"), @"");
        insta::assert_snapshot!(env.render_ok("bar.substr(4)"), @"");
        insta::assert_snapshot!(env.render_ok("bar.substr(-1)"), @"r");
        insta::assert_snapshot!(env.render_ok("bar.substr(-2)"), @"ar");
        insta::assert_snapshot!(env.render_ok("bar.substr(-3)"), @"bar");
        insta::assert_snapshot!(env.render_ok("bar.substr(-4)"), @"bar");
        insta::assert_snapshot!(env.render_ok("bar.substr(1, 0)"), @"");
        insta::assert_snapshot!(env.render_ok("bar.substr(1, 2)"), @"a");
        insta::assert_snapshot!(env.render_ok("bar.substr(1, -1)"), @"a");
        insta::assert_snapshot!(env.render_ok("bar.substr(2, -1)"), @"");
        insta::assert_snapshot!(env.render_ok("bar.substr(4, -4)"), @"");
        insta::assert_snapshot!(env.render_ok("json(odd_case.substr(1, 2))"), @"[128]");

        insta::assert_snapshot!(env.render_ok("'|' ++ empty.first_line() ++ '|'"), @"||");
        insta::assert_snapshot!(env.render_ok("'|' ++ foo_bar_nl.first_line() ++ '|'"), @"|foo|");
        insta::assert_snapshot!(env.render_ok("empty.lines().len()"), @"0");
        insta::assert_snapshot!(env.render_ok("foo_bar_nl.lines()"), @"foo bar");
        insta::assert_snapshot!(env.render_ok("json(odd.first_line())"), @"[128]");
        insta::assert_snapshot!(env.render_ok("json(odd.lines())"), @"[[128]]");

        insta::assert_snapshot!(env.render_ok("empty.split(' ').join(',')"), @"");
        insta::assert_snapshot!(env.render_ok("foo_bar_case.split(' ').join(',')"), @"foo,BAR");
        insta::assert_snapshot!(env.render_ok("foo_bar_case.split(' ', 0).join(',')"), @"");
        insta::assert_snapshot!(env.render_ok("foo_bar_case.split(' ', 1).join(',')"), @"foo BAR");
        insta::assert_snapshot!(env.render_ok("foo_bar_case.split(' ', 2).join(',')"), @"foo,BAR");
        insta::assert_snapshot!(
            env.render_ok("json(odd_case.split(regex:'(?-u)[^Az]'))"), @"[[65],[122]]");
        insta::assert_snapshot!(env.render_ok("json(odd_case.split(regex:'A'))"), @"[[],[128,122]]");

        insta::assert_snapshot!(env.render_ok("foo.replace('o', '*')"), @"f**");
        insta::assert_snapshot!(env.render_ok("foo.replace('o', '*', 0)"), @"foo");
        insta::assert_snapshot!(env.render_ok("foo.replace('o', '*', 1)"), @"f*o");
        insta::assert_snapshot!(env.render_ok("foo.replace('o', '*', 2)"), @"f**");
        insta::assert_snapshot!(env.render_ok("bar.replace(regex:'b(a)', '$0$1')"), @"baar");
        insta::assert_snapshot!(env.render_ok("json(foo.replace('o', odd))"), @"[102,128,128]");
        insta::assert_snapshot!(
            env.render_ok("json(odd_case.replace(regex:'(?-u)[^Az]', ' '))"), @"[65,32,122]");
        insta::assert_snapshot!(
            env.render_ok("json(odd_case.replace(regex:'A', ' '))"), @"[32,128,122]");

        insta::assert_snapshot!(env.render_ok("foo_bar_case.upper()"), @"FOO BAR");
        insta::assert_snapshot!(env.render_ok("foo_bar_case.lower()"), @"foo bar");
        insta::assert_snapshot!(env.render_ok("json(odd_case.upper())"), @"[65,128,90]");
        insta::assert_snapshot!(env.render_ok("json(odd_case.lower())"), @"[97,128,122]");
    }

    #[test]
    fn test_string_method() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("description", "description 1".to_owned());
        env.add_error::<String>("bad_string", "Bad");

        insta::assert_snapshot!(env.render_ok(r#""".len()"#), @"0");
        insta::assert_snapshot!(env.render_ok(r#""foo".len()"#), @"3");
        insta::assert_snapshot!(env.render_ok(r#""💩".len()"#), @"4");

        insta::assert_snapshot!(env.render_ok(r#""fooo".contains("foo")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""foo".contains("fooo")"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#"description.contains("description")"#), @"true");
        insta::assert_snapshot!(
            env.render_ok(r#""description 123".contains(description.first_line())"#),
            @"true");

        // String patterns are not stringifiable
        insta::assert_snapshot!(env.parse_err(r#""fa".starts_with(regex:'[a-f]o+')"#), @r#"
         --> 1:18
          |
        1 | "fa".starts_with(regex:'[a-f]o+')
          |                  ^-------------^
          |
          = String patterns may not be used as expression values
        "#);

        // inner template error should propagate
        insta::assert_snapshot!(env.render_ok(r#""foo".contains(bad_string)"#), @"<Error: Bad>");
        insta::assert_snapshot!(
            env.render_ok(r#""foo".contains("f" ++ bad_string) ++ "bar""#), @"<Error: Bad>bar");
        insta::assert_snapshot!(
            env.render_ok(r#""foo".contains(separate("o", "f", bad_string))"#), @"<Error: Bad>");

        insta::assert_snapshot!(env.render_ok(r#""fooo".match(regex:'[a-f]o+')"#), @"fooo");
        insta::assert_snapshot!(env.render_ok(r#""fa".match(regex:'[a-f]o+')"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""hello".match(regex:"h(ell)o")"#), @"hello");
        insta::assert_snapshot!(env.render_ok(r#""HEllo".match(regex-i:"h(ell)o")"#), @"HEllo");
        insta::assert_snapshot!(env.render_ok(r#""hEllo".match(glob:"h*o")"#), @"hEllo");
        insta::assert_snapshot!(env.render_ok(r#""Hello".match(glob:"h*o")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""HEllo".match(glob-i:"h*o")"#), @"HEllo");
        insta::assert_snapshot!(env.render_ok(r#""hello".match("he")"#), @"he");
        insta::assert_snapshot!(env.render_ok(r#""hello".match(substring:"he")"#), @"he");
        insta::assert_snapshot!(env.render_ok(r#""hello".match(exact:"he")"#), @"");

        // Evil regexes can cause invalid UTF-8 output, which nothing can
        // really be done about given we're matching against non-UTF-8 stuff a
        // lot as well.
        insta::assert_snapshot!(env.render_ok(r#""🥺".match(regex:'(?-u)^(?:.)')"#), @"<Error: incomplete utf-8 byte sequence from index 0>");

        insta::assert_snapshot!(env.parse_err(r#""hello".match(false)"#), @r#"
         --> 1:15
          |
        1 | "hello".match(false)
          |               ^---^
          |
          = Expected string pattern
        "#);
        insta::assert_snapshot!(env.parse_err(r#""🥺".match(not-a-pattern:"abc")"#), @r#"
         --> 1:11
          |
        1 | "🥺".match(not-a-pattern:"abc")
          |           ^-----------------^
          |
          = Bad string pattern
        Invalid string pattern kind `not-a-pattern:`
        "#);

        insta::assert_snapshot!(env.render_ok(r#""".first_line()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""foo\nbar".first_line()"#), @"foo");

        insta::assert_snapshot!(env.render_ok(r#""".lines()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""a\nb\nc\n".lines()"#), @"a b c");

        insta::assert_snapshot!(env.render_ok(r#""".split(",")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""a,b,c".split(",")"#), @"a b c");
        insta::assert_snapshot!(env.render_ok(r#""a::b::c::d".split("::")"#), @"a b c d");
        insta::assert_snapshot!(env.render_ok(r#""a,b,c,d".split(",", 0)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""a,b,c,d".split(",", 2)"#), @"a b,c,d");
        insta::assert_snapshot!(env.render_ok(r#""a,b,c,d".split(",", 3)"#), @"a b c,d");
        insta::assert_snapshot!(env.render_ok(r#""a,b,c,d".split(",", 10)"#), @"a b c d");
        insta::assert_snapshot!(env.render_ok(r#""abc".split(",", -1)"#), @"<Error: out of range integral type conversion attempted>");
        insta::assert_snapshot!(env.render_ok(r#"json("a1b2c3".split(regex:'\d+'))"#), @r#"["a","b","c",""]"#);
        insta::assert_snapshot!(env.render_ok(r#""foo  bar   baz".split(regex:'\s+')"#), @"foo bar baz");
        insta::assert_snapshot!(env.render_ok(r#""a1b2c3d4".split(regex:'\d+', 3)"#), @"a b c3d4");
        insta::assert_snapshot!(env.render_ok(r#"json("hello world".split(regex-i:"WORLD"))"#), @r#"["hello ",""]"#);

        insta::assert_snapshot!(env.render_ok("''.upper()"), @"");
        insta::assert_snapshot!(env.render_ok("'ABCabc 123!@#'.upper()"), @"ABCABC 123!@#");
        insta::assert_snapshot!(env.render_ok("''.lower()"), @"");
        insta::assert_snapshot!(env.render_ok("'ABCabc 123!@#'.lower()"), @"abcabc 123!@#");

        insta::assert_snapshot!(env.render_ok(r#""".starts_with("")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""everything".starts_with("")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""".starts_with("foo")"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#""foo".starts_with("foo")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""foobar".starts_with("foo")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""foobar".starts_with("bar")"#), @"false");

        insta::assert_snapshot!(env.render_ok(r#""".ends_with("")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""everything".ends_with("")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""".ends_with("foo")"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#""foo".ends_with("foo")"#), @"true");
        insta::assert_snapshot!(env.render_ok(r#""foobar".ends_with("foo")"#), @"false");
        insta::assert_snapshot!(env.render_ok(r#""foobar".ends_with("bar")"#), @"true");

        insta::assert_snapshot!(env.render_ok(r#""".remove_prefix("wip: ")"#), @"");
        insta::assert_snapshot!(
            env.render_ok(r#""wip: testing".remove_prefix("wip: ")"#),
            @"testing");

        insta::assert_snapshot!(
            env.render_ok(r#""bar@my.example.com".remove_suffix("@other.example.com")"#),
            @"bar@my.example.com");
        insta::assert_snapshot!(
            env.render_ok(r#""bar@other.example.com".remove_suffix("@other.example.com")"#),
            @"bar");

        insta::assert_snapshot!(env.render_ok(r#"" \n \r    \t \r ".trim()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"" \n \r foo  bar \t \r ".trim()"#), @"foo  bar");

        insta::assert_snapshot!(env.render_ok(r#"" \n \r    \t \r ".trim_start()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"" \n \r foo  bar \t \r ".trim_start()"#), @"foo  bar");

        insta::assert_snapshot!(env.render_ok(r#"" \n \r    \t \r ".trim_end()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"" \n \r foo  bar \t \r ".trim_end()"#), @"\n\r foo  bar");

        insta::assert_snapshot!(env.render_ok(r#""foo".substr(0, 0)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""foo".substr(0, 1)"#), @"f");
        insta::assert_snapshot!(env.render_ok(r#""foo".substr(0, 3)"#), @"foo");
        insta::assert_snapshot!(env.render_ok(r#""foo".substr(0, 4)"#), @"foo");
        insta::assert_snapshot!(env.render_ok(r#""foo".substr(1, 3)"#), @"oo");
        insta::assert_snapshot!(env.render_ok(r#""foo".substr(1)"#), @"oo");
        insta::assert_snapshot!(env.render_ok(r#""foo".substr(0)"#), @"foo");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(2, -1)"#), @"cde");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(-3, 99)"#), @"def");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(-3)"#), @"def");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(-6, 99)"#), @"abcdef");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(-7, 1)"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(-100)"#), @"abcdef");

        // non-ascii characters
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(2, -1)"#), @"c💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(3, -3)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(3, -4)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(6, -3)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(7, -3)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(3, 4)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(3, 6)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(3, 7)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-1, 7)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-3, 7)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-4, 7)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(0)"#), @"abc💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(1)"#), @"bc💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(3)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(4)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-5)"#), @"c💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-4)"#), @"💩");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-3)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-2)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abc💩".substr(-1)"#), @"");

        // ranges with end > start are empty
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(4, 2)"#), @"");
        insta::assert_snapshot!(env.render_ok(r#""abcdef".substr(-2, -4)"#), @"");

        insta::assert_snapshot!(env.render_ok(r#""hello".escape_json()"#), @r#""hello""#);
        insta::assert_snapshot!(env.render_ok(r#""he \n ll \n \" o".escape_json()"#), @r#""he \n ll \n \" o""#);

        // simple substring replacement
        insta::assert_snapshot!(env.render_ok(r#""hello world".replace("world", "jj")"#), @"hello jj");
        insta::assert_snapshot!(env.render_ok(r#""hello world world".replace("world", "jj")"#), @"hello jj jj");
        insta::assert_snapshot!(env.render_ok(r#""hello".replace("missing", "jj")"#), @"hello");

        // replace with limit >=0
        insta::assert_snapshot!(env.render_ok(r#""hello world world".replace("world", "jj", 0)"#), @"hello world world");
        insta::assert_snapshot!(env.render_ok(r#""hello world world".replace("world", "jj", 1)"#), @"hello jj world");
        insta::assert_snapshot!(env.render_ok(r#""hello world world world".replace("world", "jj", 2)"#), @"hello jj jj world");

        // replace with limit <0 (error due to negative limit)
        insta::assert_snapshot!(env.render_ok(r#""hello world world".replace("world", "jj", -1)"#), @"<Error: out of range integral type conversion attempted>");
        insta::assert_snapshot!(env.render_ok(r#""hello world world".replace("world", "jj", -5)"#), @"<Error: out of range integral type conversion attempted>");

        // replace with regex patterns
        insta::assert_snapshot!(env.render_ok(r#""hello123world456".replace(regex:'\d+', "X")"#), @"helloXworldX");
        insta::assert_snapshot!(env.render_ok(r#""hello123world456".replace(regex:'\d+', "X", 1)"#), @"helloXworld456");

        // replace with regex patterns (capture groups)
        insta::assert_snapshot!(env.render_ok(r#""HELLO    WORLD".replace(regex-i:"(hello) +(world)", "$2 $1")"#), @"WORLD HELLO");
        insta::assert_snapshot!(env.render_ok(r#""abc123".replace(regex:"([a-z]+)([0-9]+)", "$2-$1")"#), @"123-abc");
        insta::assert_snapshot!(env.render_ok(r#""foo123bar".replace(regex:'\d+', "[$0]")"#), @"foo[123]bar");

        // replace with regex patterns (case insensitive)
        insta::assert_snapshot!(env.render_ok(r#""Hello World".replace(regex-i:"hello", "hi")"#), @"hi World");
        insta::assert_snapshot!(env.render_ok(r#""Hello World Hello".replace(regex-i:"hello", "hi")"#), @"hi World hi");
        insta::assert_snapshot!(env.render_ok(r#""Hello World Hello".replace(regex-i:"hello", "hi", 1)"#), @"hi World Hello");

        // replace with strings that look regex-y ($n patterns are always expanded)
        insta::assert_snapshot!(env.render_ok(r#"'hello\d+world'.replace('\d+', "X")"#), @"helloXworld");
        insta::assert_snapshot!(env.render_ok(r#""(foo)($1)bar".replace("$1", "$2")"#), @"(foo)()bar");
        insta::assert_snapshot!(env.render_ok(r#""test(abc)end".replace("(abc)", "X")"#), @"testXend");

        // replace with templates
        insta::assert_snapshot!(env.render_ok(r#""hello world".replace("world", description.first_line())"#), @"hello description 1");

        // replace with error
        insta::assert_snapshot!(env.render_ok(r#""hello world".replace("world", bad_string)"#), @"<Error: Bad>");
    }

    #[test]
    fn test_config_value_method() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("boolean", new_config_value(true));
        env.add_literal("integer", new_config_value(42));
        env.add_literal("string", new_config_value("foo"));
        env.add_literal("string_list", new_config_array(["foo", "bar"]));

        insta::assert_snapshot!(env.render_ok("boolean"), @"true");
        insta::assert_snapshot!(env.render_ok("integer"), @"42");
        insta::assert_snapshot!(env.render_ok("string"), @r#""foo""#);
        insta::assert_snapshot!(env.render_ok("string_list"), @r#"["foo", "bar"]"#);

        insta::assert_snapshot!(env.render_ok("boolean.as_boolean()"), @"true");
        insta::assert_snapshot!(env.render_ok("integer.as_integer()"), @"42");
        insta::assert_snapshot!(env.render_ok("string.as_string()"), @"foo");
        insta::assert_snapshot!(env.render_ok("string_list.as_string_list()"), @"foo bar");

        insta::assert_snapshot!(
            env.render_ok("boolean.as_integer()"),
            @"<Error: invalid type: boolean `true`, expected i64>");
        insta::assert_snapshot!(
            env.render_ok("integer.as_string()"),
            @"<Error: invalid type: integer `42`, expected a string>");
        insta::assert_snapshot!(
            env.render_ok("string.as_string_list()"),
            @r#"<Error: invalid type: string "foo", expected a sequence>"#);
        insta::assert_snapshot!(
            env.render_ok("string_list.as_boolean()"),
            @"<Error: invalid type: sequence, expected a boolean>");
    }

    #[test]
    fn test_signature_and_email_methods() {
        let mut env = TestTemplateEnv::new();

        env.add_literal(
            "author",
            new_signature("Test User", "test.user@example.com"),
        );
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Test User <test.user@example.com>");
        insta::assert_snapshot!(env.render_ok(r#"author.name()"#), @"Test User");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"test.user@example.com");
        insta::assert_snapshot!(env.render_ok("author.email().local()"), @"test.user");
        insta::assert_snapshot!(env.render_ok("author.email().domain()"), @"example.com");
        insta::assert_snapshot!(env.render_ok("author.timestamp()"), @"1970-01-01 00:00:00.000 +00:00");

        env.add_literal(
            "author",
            new_signature("Another Test User", "test.user@example.com"),
        );
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Another Test User <test.user@example.com>");
        insta::assert_snapshot!(env.render_ok(r#"author.name()"#), @"Another Test User");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"test.user@example.com");

        env.add_literal(
            "author",
            new_signature("Test User", "test.user@invalid@example.com"),
        );
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Test User <test.user@invalid@example.com>");
        insta::assert_snapshot!(env.render_ok(r#"author.name()"#), @"Test User");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"test.user@invalid@example.com");
        insta::assert_snapshot!(env.render_ok("author.email().local()"), @"test.user");
        insta::assert_snapshot!(env.render_ok("author.email().domain()"), @"invalid@example.com");

        env.add_literal("author", new_signature("Test User", "test.user"));
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Test User <test.user>");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"test.user");
        insta::assert_snapshot!(env.render_ok("author.email().local()"), @"test.user");
        insta::assert_snapshot!(env.render_ok("author.email().domain()"), @"");

        env.add_literal(
            "author",
            new_signature("Test User", "test.user+tag@example.com"),
        );
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Test User <test.user+tag@example.com>");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"test.user+tag@example.com");
        insta::assert_snapshot!(env.render_ok("author.email().local()"), @"test.user+tag");
        insta::assert_snapshot!(env.render_ok("author.email().domain()"), @"example.com");

        env.add_literal("author", new_signature("Test User", "x@y"));
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Test User <x@y>");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"x@y");
        insta::assert_snapshot!(env.render_ok("author.email().local()"), @"x");
        insta::assert_snapshot!(env.render_ok("author.email().domain()"), @"y");

        env.add_literal("author", new_signature("", "test.user@example.com"));
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"<test.user@example.com>");
        insta::assert_snapshot!(env.render_ok(r#"author.name()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"test.user@example.com");

        env.add_literal("author", new_signature("Test User", ""));
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"Test User");
        insta::assert_snapshot!(env.render_ok(r#"author.name()"#), @"Test User");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"");
        insta::assert_snapshot!(env.render_ok("author.email().local()"), @"");
        insta::assert_snapshot!(env.render_ok("author.email().domain()"), @"");

        env.add_literal("author", new_signature("", ""));
        insta::assert_snapshot!(env.render_ok(r#"author"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"author.name()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"author.email()"#), @"");
    }

    #[test]
    fn test_size_hint_method() {
        let mut env = TestTemplateEnv::new();

        env.add_literal("unbounded", (5, None));
        insta::assert_snapshot!(env.render_ok(r#"unbounded.lower()"#), @"5");
        insta::assert_snapshot!(env.render_ok(r#"unbounded.upper()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"unbounded.exact()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"unbounded.zero()"#), @"false");

        env.add_literal("bounded", (0, Some(10)));
        insta::assert_snapshot!(env.render_ok(r#"bounded.lower()"#), @"0");
        insta::assert_snapshot!(env.render_ok(r#"bounded.upper()"#), @"10");
        insta::assert_snapshot!(env.render_ok(r#"bounded.exact()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"bounded.zero()"#), @"false");

        env.add_literal("zero", (0, Some(0)));
        insta::assert_snapshot!(env.render_ok(r#"zero.lower()"#), @"0");
        insta::assert_snapshot!(env.render_ok(r#"zero.upper()"#), @"0");
        insta::assert_snapshot!(env.render_ok(r#"zero.exact()"#), @"0");
        insta::assert_snapshot!(env.render_ok(r#"zero.zero()"#), @"true");
    }

    #[test]
    fn test_timestamp_method() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("now", Timestamp::now());
        env.add_literal("t0", new_timestamp(0, 0));
        env.add_literal("t0_plus1", new_timestamp(0, 60));
        env.add_literal("tmax", new_timestamp(i64::MAX, 0));

        // Unformattable timestamp
        insta::assert_snapshot!(env.render_ok("tmax"),
            @"<Error: Out-of-range date>");

        insta::assert_snapshot!(
            env.render_ok(r#"t0.format("%Y%m%d %H:%M:%S")"#),
            @"19700101 00:00:00");

        // Invalid format string
        insta::assert_snapshot!(env.parse_err(r#"t0.format("%_")"#), @r#"
         --> 1:11
          |
        1 | t0.format("%_")
          |           ^--^
          |
          = Invalid time format
        strftime formatting failed: expected to find specifier directive after flag `_`, but found end of format string
        "#);

        // Dynamic format string
        env.add_dynamic_literal("good_dyn_format", "%Y%m".to_owned());
        env.add_dynamic_literal("bad_dyn_format", "%_".to_owned());
        insta::assert_snapshot!(env.render_ok("t0.format(good_dyn_format)"), @"197001");
        insta::assert_snapshot!(
            env.render_ok("t0.format(bad_dyn_format)"),
            @"<Error: strftime formatting failed: expected to find specifier directive after flag `_`, but found end of format string>");

        // Literal alias expansion
        env.add_alias("time_format", r#""%Y-%m-%d""#);
        env.add_alias("bad_time_format", r#""%_""#);
        insta::assert_snapshot!(env.render_ok(r#"t0.format(time_format)"#), @"1970-01-01");
        insta::assert_snapshot!(env.parse_err(r#"t0.format(bad_time_format)"#), @r#"
         --> 1:11
          |
        1 | t0.format(bad_time_format)
          |           ^-------------^
          |
          = In alias `bad_time_format`
         --> 1:1
          |
        1 | "%_"
          | ^--^
          |
          = Invalid time format
        strftime formatting failed: expected to find specifier directive after flag `_`, but found end of format string
        "#);

        insta::assert_snapshot!(env.render_ok("t0_plus1.utc()"), @"1970-01-01 00:00:00.000 +00:00");

        // TODO: exercise ago() and local() deterministically
        // Just make sure these methods work for now
        assert!(!env.render_ok("now.ago()").is_empty());
        assert!(!env.render_ok("now.local()").is_empty());

        insta::assert_snapshot!(env.render_ok("t0.after('1969')"), @"true");
        insta::assert_snapshot!(env.render_ok("t0.before('1969')"), @"false");
        insta::assert_snapshot!(env.render_ok("t0.after('now')"), @"false");
        insta::assert_snapshot!(env.render_ok("t0.before('now')"), @"true");
        insta::assert_snapshot!(env.parse_err("t0.before('invalid')"), @"
         --> 1:11
          |
        1 | t0.before('invalid')
          |           ^-------^
          |
          = Invalid date pattern
        expected a weekday, month name, or relative time unit at position 0..7
        ");
        insta::assert_snapshot!(env.parse_err("t0.before('invalid')"), @"
         --> 1:11
          |
        1 | t0.before('invalid')
          |           ^-------^
          |
          = Invalid date pattern
        expected a weekday, month name, or relative time unit at position 0..7
        ");

        // Can only compare timestamps against string literals
        insta::assert_snapshot!(env.parse_err("t0.after(t0)"), @"
         --> 1:10
          |
        1 | t0.after(t0)
          |          ^^
          |
          = Expected string literal
        ");
        insta::assert_snapshot!(env.parse_err("t0.before(t0)"), @"
         --> 1:11
          |
        1 | t0.before(t0)
          |           ^^
          |
          = Expected string literal
        ");

        insta::assert_snapshot!(env.render_ok("t0.since(t0_plus1)"), @"1970-01-01 01:00:00.000 +01:00 - 1970-01-01 00:00:00.000 +00:00");
        insta::assert_snapshot!(env.render_ok("t0_plus1.since(t0)"), @"1970-01-01 00:00:00.000 +00:00 - 1970-01-01 01:00:00.000 +01:00");
        insta::assert_snapshot!(env.parse_err("t0.since(false)"), @"
         --> 1:10
          |
        1 | t0.since(false)
          |          ^---^
          |
          = Expected expression of type `Timestamp`, but actual type is `Boolean`
        ");
    }

    #[test]
    fn test_timestamp_range_method() {
        let mut env = TestTemplateEnv::new();
        env.add_literal(
            "instant",
            TimestampRange {
                start: new_timestamp(0, 0),
                end: new_timestamp(0, 0),
            },
        );
        env.add_literal(
            "one_msec",
            TimestampRange {
                start: new_timestamp(0, 0),
                end: new_timestamp(1, -60),
            },
        );

        insta::assert_snapshot!(
            env.render_ok("instant.start().format('%Y%m%d %H:%M:%S %Z')"),
            @"19700101 00:00:00 UTC");
        insta::assert_snapshot!(
            env.render_ok("one_msec.end().format('%Y%m%d %H:%M:%S %Z')"),
            @"19691231 23:00:00 -01");

        insta::assert_snapshot!(
            env.render_ok("instant.duration()"), @"less than a microsecond");
        insta::assert_snapshot!(
            env.render_ok("one_msec.duration()"), @"1 millisecond");
    }

    #[test]
    fn test_fill_function() {
        let mut env = TestTemplateEnv::new();
        env.add_color("error", crossterm::style::Color::DarkRed);

        insta::assert_snapshot!(
            env.render_ok(r#"fill(20, "The quick fox jumps over the " ++
                                  label("error", "lazy") ++ " dog\n")"#),
            @"
        The quick fox jumps
        over the [38;5;1mlazy[39m dog
        ");

        // A low value will not chop words, but can chop a label by words
        insta::assert_snapshot!(
            env.render_ok(r#"fill(9, "Longlonglongword an some short words " ++
                                  label("error", "longlonglongword and short words") ++
                                  " back out\n")"#),
            @"
        Longlonglongword
        an some
        short
        words
        [38;5;1mlonglonglongword[39m
        [38;5;1mand short[39m
        [38;5;1mwords[39m
        back out
        ");

        // Filling to 0 means breaking at every word
        insta::assert_snapshot!(
            env.render_ok(r#"fill(0, "The quick fox jumps over the " ++
                                  label("error", "lazy") ++ " dog\n")"#),
            @"
        The
        quick
        fox
        jumps
        over
        the
        [38;5;1mlazy[39m
        dog
        ");

        // Filling to -0 is the same as 0
        insta::assert_snapshot!(
            env.render_ok(r#"fill(-0, "The quick fox jumps over the " ++
                                  label("error", "lazy") ++ " dog\n")"#),
            @"
        The
        quick
        fox
        jumps
        over
        the
        [38;5;1mlazy[39m
        dog
        ");

        // Filling to negative width is an error
        insta::assert_snapshot!(
            env.render_ok(r#"fill(-10, "The quick fox jumps over the " ++
                                  label("error", "lazy") ++ " dog\n")"#),
            @"[38;5;1m<Error: out of range integral type conversion attempted>[39m");

        // Word-wrap, then indent
        insta::assert_snapshot!(
            env.render_ok(r#""START marker to help insta\n" ++
                             indent("    ", fill(20, "The quick fox jumps over the " ++
                                                 label("error", "lazy") ++ " dog\n"))"#),
            @"
        START marker to help insta
            The quick fox jumps
            over the [38;5;1mlazy[39m dog
        ");

        // Word-wrap indented (no special handling for leading spaces)
        insta::assert_snapshot!(
            env.render_ok(r#""START marker to help insta\n" ++
                             fill(20, indent("    ", "The quick fox jumps over the " ++
                                             label("error", "lazy") ++ " dog\n"))"#),
            @"
        START marker to help insta
            The quick fox
        jumps over the [38;5;1mlazy[39m
        dog
        ");
    }

    #[test]
    fn test_replace_function() {
        let mut env = TestTemplateEnv::new();
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);

        // Can replace a single match.
        insta::assert_snapshot!(
            env.render_ok(r#"replace("Hi", label("error", "Hi world"), |_| "Hello")"#),
            @"[38;5;1mHello world[39m");

        // Can replace multiple matches.
        insta::assert_snapshot!(
            env.render_ok(r#"replace("Hi", label("error", "Hi Hi world"), |_| "Hello")"#),
            @"[38;5;1mHello Hello world[39m");

        // Text passed to the replacement function does not have its formatting
        // preserved.
        insta::assert_snapshot!(
            env.render_ok(r#"replace("ello w",
                                     label("error", "Hello") ++ " " ++ label("warning", "world"),
                                     |c| c.get(0).upper())"#),
            @"[38;5;1mHELLO W[38;5;3morld[39m");

        // Access capture groups by index.
        insta::assert_snapshot!(
            env.render_ok(r#"replace(regex-i:"(ello) (w)",
                                     label("error", "HELLO") ++ " " ++ label("warning", "world"),
                                     |c| c.get(1).lower() ++ " " ++ c.get(2).upper())"#),
            @"[38;5;1mHello W[38;5;3morld[39m");

        // Access capture groups by name.
        insta::assert_snapshot!(
            env.render_ok(r#"replace(regex-i:'(?P<h>ello) (?P<w>w)',
                                     label("error", "HELLO") ++ " " ++ label("warning", "world"),
                                     |c| c.name("h").lower() ++ " " ++ c.name("w").upper())"#),
            @"[38;5;1mHello W[38;5;3morld[39m");

        // Access optional capture groups by index.
        insta::assert_snapshot!(
            env.render_ok(r#"replace(regex-i:"(hello) (b)?",
                                     label("error", "HELLO") ++ " " ++ label("warning", "world"),
                                     |c| c.get(1).lower() ++ " " ++ c.get(2).upper())"#),
            @"[38;5;1mhello [38;5;3mworld[39m");

        // Access optional capture groups by name.
        insta::assert_snapshot!(
            env.render_ok(r#"replace(regex-i:'(?P<h>ello) (?P<b>b)',
                                     label("error", "HELLO") ++ " " ++ label("warning", "world"),
                                     |c| c.name("h").lower() ++ " " ++ c.name("b").upper())"#),
            @"[38;5;1mHELLO[39m [38;5;3mworld[39m");

        // .len() indicates number of capture groups (including full match).
        insta::assert_snapshot!(
            env.render_ok(r#"replace(regex:"(a)(b)", "ab", |c| c.len())"#),
            @"3");

        // Out-of-bounds index throws an error.
        insta::assert_snapshot!(
            env.render_ok(r#"replace("Hi", "Hi world", |c| c.get(99))"#),
            @"[38;5;1m<Error: Could not get capture group with index 99>[39m world");

        // Unknown named group throws an error.
        insta::assert_snapshot!(
            env.render_ok(r#"replace("Hi", "Hi world", |c| c.name("no_such_group"))"#),
            @"[38;5;1m<Error: Could not get capture group with name no_such_group>[39m world");

        // Invalid UTF-8 in a capture group isn't an error.
        insta::assert_snapshot!(
            env.render_ok(r#"replace(regex:'(?-u)^(.{3})(.)$', "🥺", |c| json(c.get(1)))"#),
            @"[240,159,165]");
    }

    #[test]
    fn test_indent_function() {
        let mut env = TestTemplateEnv::new();
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);
        env.add_color("hint", crossterm::style::Color::DarkCyan);

        // Empty line shouldn't be indented. Not using insta here because we test
        // whitespace existence.
        assert_eq!(env.render_ok(r#"indent("__", "")"#), "");
        assert_eq!(env.render_ok(r#"indent("__", "\n")"#), "\n");
        assert_eq!(env.render_ok(r#"indent("__", "a\n\nb")"#), "__a\n\n__b");

        // "\n" at end of labeled text
        insta::assert_snapshot!(
            env.render_ok(r#"indent("__", label("error", "a\n") ++ label("warning", "b\n"))"#),
            @"
        [38;5;1m__a[39m
        [38;5;3m__b[39m
        ");

        // "\n" in labeled text
        insta::assert_snapshot!(
            env.render_ok(r#"indent("__", label("error", "a") ++ label("warning", "b\nc"))"#),
            @"
        [38;5;1m__a[38;5;3mb[39m
        [38;5;3m__c[39m
        ");

        // Labeled prefix + unlabeled content
        insta::assert_snapshot!(
            env.render_ok(r#"indent(label("error", "XX"), "a\nb\n")"#),
            @"
        [38;5;1mXX[39ma
        [38;5;1mXX[39mb
        ");

        // Nested indent, silly but works
        insta::assert_snapshot!(
            env.render_ok(r#"indent(label("hint", "A"),
                                    label("warning", indent(label("hint", "B"),
                                                            label("error", "x\n") ++ "y")))"#),
            @"
        [38;5;6mAB[38;5;1mx[39m
        [38;5;6mAB[38;5;3my[39m
        ");
    }

    #[test]
    fn test_pad_function() {
        let mut env = TestTemplateEnv::new();
        env.add_error::<String>("bad_string", "Bad");
        env.add_color("red", crossterm::style::Color::Red);
        env.add_color("cyan", crossterm::style::Color::DarkCyan);

        // Default fill_char is ' '
        insta::assert_snapshot!(
            env.render_ok(r"'{' ++ pad_start(5, label('red', 'foo')) ++ '}'"),
            @"{  [38;5;9mfoo[39m}");
        insta::assert_snapshot!(
            env.render_ok(r"'{' ++ pad_end(5, label('red', 'foo')) ++ '}'"),
            @"{[38;5;9mfoo[39m  }");
        insta::assert_snapshot!(
            env.render_ok(r"'{' ++ pad_centered(5, label('red', 'foo')) ++ '}'"),
            @"{ [38;5;9mfoo[39m }");

        // Labeled fill char
        insta::assert_snapshot!(
            env.render_ok(r"pad_start(5, label('red', 'foo'), fill_char=label('cyan', '='))"),
            @"[38;5;6m==[38;5;9mfoo[39m");
        insta::assert_snapshot!(
            env.render_ok(r"pad_end(5, label('red', 'foo'), fill_char=label('cyan', '='))"),
            @"[38;5;9mfoo[38;5;6m==[39m");
        insta::assert_snapshot!(
            env.render_ok(r"pad_centered(5, label('red', 'foo'), fill_char=label('cyan', '='))"),
            @"[38;5;6m=[38;5;9mfoo[38;5;6m=[39m");

        // Error in fill char: the output looks odd (because the error message
        // isn't 1-width character), but is still readable.
        insta::assert_snapshot!(
            env.render_ok(r"pad_start(3, 'foo', fill_char=bad_string)"),
            @"foo");
        insta::assert_snapshot!(
            env.render_ok(r"pad_end(5, 'foo', fill_char=bad_string)"),
            @"foo<<Error: Error: Bad>Bad>");
        insta::assert_snapshot!(
            env.render_ok(r"pad_centered(5, 'foo', fill_char=bad_string)"),
            @"<Error: Bad>foo<Error: Bad>");

        // Invalid pad width is not a parse error
        insta::assert_snapshot!(
            env.render_ok("pad_start(-1, 'foo')"),
            @"<Error: out of range integral type conversion attempted>");
    }

    #[test]
    fn test_hash_function() {
        let mut env = TestTemplateEnv::new();
        env.add_color("red", crossterm::style::Color::Red);

        // hash is currently of stringified content
        // NOTE: hash algo and per-type behavior are not codified requirements
        assert_eq!(env.render_ok("hash(false)"), env.render_ok("hash('false')"));
        assert_eq!(env.render_ok("hash(0)"), env.render_ok("hash('0')"));
        assert_eq!(
            env.render_ok("hash(0)"),
            env.render_ok("hash(label('red', '0'))")
        );
    }

    #[test]
    fn test_truncate_function() {
        let mut env = TestTemplateEnv::new();
        env.add_color("red", crossterm::style::Color::Red);

        insta::assert_snapshot!(
            env.render_ok(r"truncate_start(2, label('red', 'foobar')) ++ 'baz'"),
            @"[38;5;9mar[39mbaz");
        insta::assert_snapshot!(
            env.render_ok("truncate_start(5, 'foo', 'bar')"), @"foo");
        insta::assert_snapshot!(
            env.render_ok("truncate_start(9, 'foobarbazquux', 'dotdot')"), @"dotdotuux");

        insta::assert_snapshot!(
            env.render_ok(r"truncate_end(2, label('red', 'foobar')) ++ 'baz'"),
            @"[38;5;9mfo[39mbaz");
        insta::assert_snapshot!(
            env.render_ok("truncate_end(5, 'foo', 'bar')"), @"foo");
        insta::assert_snapshot!(
            env.render_ok("truncate_end(9, 'foobarbazquux', 'dotdot')"), @"foodotdot");

        // invalid truncate width is not a parse error
        insta::assert_snapshot!(
            env.render_ok("truncate_end(-1, 'foo')"),
            @"<Error: out of range integral type conversion attempted>");
    }

    #[test]
    fn test_label_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("empty", true);
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);

        // Literal
        insta::assert_snapshot!(
            env.render_labels(r#"label("error", "text")"#),
            @"[38;5;1m<<error::text>>[39m");

        // Evaluated property
        insta::assert_snapshot!(
            env.render_labels(r#"label("error".first_line(), "text")"#),
            @"[38;5;1m<<error::text>>[39m");

        // Property evaluation error
        insta::assert_snapshot!(
            env.render_labels("label(fill(-1, 'foo'), 'text')"),
            @"[38;5;1m<<error::<>><<error heading::Error: >><<error::out of range integral type conversion attempted>>>[39m");

        // Template
        insta::assert_snapshot!(
            env.render_labels(r#"label(if(empty, "error", "warning"), "text")"#),
            @"[38;5;1m<<error::text>>[39m");
    }

    #[test]
    fn test_raw_escape_sequence_function_strip_labels() {
        let mut env = TestTemplateEnv::new();
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);

        insta::assert_snapshot!(
            env.render_ok(r#"raw_escape_sequence(label("error warning", "text"))"#),
            @"text",
        );
    }

    #[test]
    fn test_raw_escape_sequence_function_ansi_escape() {
        let env = TestTemplateEnv::new();

        // Sanitize ANSI escape without raw_escape_sequence
        insta::assert_snapshot!(env.render_ok(r#""\e""#), @"␛");
        insta::assert_snapshot!(env.render_ok(r#""\x1b""#), @"␛");
        insta::assert_snapshot!(env.render_ok(r#""\x1B""#), @"␛");
        insta::assert_snapshot!(
            env.render_ok(r#""]8;;"
                ++ "http://example.com"
                ++ "\e\\"
                ++ "Example"
                ++ "\x1b]8;;\x1B\\""#),
            @r"␛]8;;http://example.com␛\Example␛]8;;␛\");

        // Don't sanitize ANSI escape with raw_escape_sequence
        insta::assert_snapshot!(env.render_ok(r#"raw_escape_sequence("\e")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"raw_escape_sequence("\x1b")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"raw_escape_sequence("\x1B")"#), @"");
        insta::assert_snapshot!(
            env.render_ok(r#"raw_escape_sequence("]8;;"
                ++ "http://example.com"
                ++ "\e\\"
                ++ "Example"
                ++ "\x1b]8;;\x1B\\")"#),
            @r"]8;;http://example.com\Example]8;;\");
    }

    #[test]
    fn test_hyperlink_function_with_color() {
        let mut env = TestTemplateEnv::new();
        env.add_error::<String>("bad_string", "Bad");
        // With ColorFormatter, hyperlink emits OSC 8 escape sequences
        insta::assert_snapshot!(
            env.render_ok(r#"hyperlink("http://example.com", "Example")"#),
            @r"]8;;http://example.com\Example]8;;\");
        insta::assert_snapshot!(
            env.render_ok(r#"hyperlink(bad_string, "Example")"#),
            @"<Error: Bad>");
    }

    #[test]
    fn test_hyperlink_function_without_color() {
        let env = TestTemplateEnv::new();
        // With PlainTextFormatter, hyperlink shows just the text
        insta::assert_snapshot!(
            env.render_plain(r#"hyperlink("http://example.com", "Example")"#),
            @"Example");
    }

    #[test]
    fn test_hyperlink_function_custom_fallback() {
        let env = TestTemplateEnv::new();
        // Custom fallback is used when not outputting to color terminal
        insta::assert_snapshot!(
            env.render_plain(r#"hyperlink("http://example.com", "Example", "URL: http://example.com")"#),
            @"URL: http://example.com");
    }

    #[test]
    fn test_hyperlink_function_stringify() {
        let env = TestTemplateEnv::new();
        // stringify() strips hyperlink to just text
        insta::assert_snapshot!(
            env.render_ok(r#"stringify(hyperlink("http://example.com", "Example"))"#),
            @"Example");
        // stringify then can be manipulated as plain text
        insta::assert_snapshot!(
            env.render_ok(r#"stringify(hyperlink("http://example.com", "Example")).upper()"#),
            @"EXAMPLE");
    }

    #[test]
    fn test_hyperlink_function_with_separate() {
        let env = TestTemplateEnv::new();
        // separate() uses FormatRecorder internally; hyperlinks are preserved
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" | ", hyperlink("http://a.com", "A"), hyperlink("http://b.com", "B"))"#),
            @r"]8;;http://a.com\A]8;;\ | ]8;;http://b.com\B]8;;\");
    }

    #[test]
    fn test_hyperlink_function_with_coalesce() {
        let env = TestTemplateEnv::new();
        // coalesce() uses FormatRecorder; hyperlinks are preserved
        insta::assert_snapshot!(
            env.render_ok(r#"coalesce(hyperlink("http://example.com", "Link"), "fallback")"#),
            @r"]8;;http://example.com\Link]8;;\");
        // Falls back to second when hyperlink text is empty
        insta::assert_snapshot!(
            env.render_ok(r#"coalesce(hyperlink("http://example.com", ""), "fallback")"#),
            @"fallback");
    }

    #[test]
    fn test_hyperlink_function_with_if() {
        let env = TestTemplateEnv::new();
        // if() does not use FormatRecorder; hyperlinks work directly
        insta::assert_snapshot!(
            env.render_ok(r#"if(true, hyperlink("http://example.com", "Yes"), "No")"#),
            @r"]8;;http://example.com\Yes]8;;\");
        insta::assert_snapshot!(
            env.render_ok(r#"if(false, "Yes", hyperlink("http://example.com", "No"))"#),
            @r"]8;;http://example.com\No]8;;\");
    }

    #[test]
    fn test_hyperlink_function_plain_with_separate() {
        let env = TestTemplateEnv::new();
        // When rendering plain, hyperlinks should fall back to text
        insta::assert_snapshot!(
            env.render_plain(r#"separate(" | ", hyperlink("http://a.com", "A"), hyperlink("http://b.com", "B"))"#),
            @"A | B");
    }

    #[test]
    fn test_stringify_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("none_i64", None::<i64>);
        env.add_literal("ascii_bstr", BString::from("foo"));
        env.add_literal("odd_bstr", BString::from(b"\x80"));
        env.add_color("error", crossterm::style::Color::DarkRed);

        insta::assert_snapshot!(env.render_ok("stringify(false)"), @"false");
        insta::assert_snapshot!(env.render_ok("stringify(42).len()"), @"2");
        insta::assert_snapshot!(env.render_ok("stringify(none_i64)"), @"");
        insta::assert_snapshot!(env.render_ok("stringify(ascii_bstr)"), @"foo");
        insta::assert_snapshot!(
            env.render_ok("stringify(odd_bstr)"),
            @"[38;5;1m<Error: invalid utf-8 sequence of 1 bytes from index 0>[39m");
        insta::assert_snapshot!(env.render_ok("stringify(label('error', 'text'))"), @"text");
    }

    #[test]
    fn test_json_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("none_i64", None::<i64>);
        env.add_literal("ascii_bstr", BString::from("foo"));
        env.add_literal("fs_path", PathBuf::from("file"));
        env.add_literal("none_fs_path", None::<PathBuf>);
        env.add_literal("string_list", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_literal("config_value_table", new_config_table([("foo", "bar")]));
        env.add_literal("some_cfgval", Some(new_config_value(1)));
        env.add_literal("none_cfgval", None::<ConfigValueWrapper>);
        env.add_literal(
            "signature",
            Signature {
                name: "Test User".to_owned(),
                email: "test.user@example.com".to_owned(),
                timestamp: Timestamp {
                    timestamp: MillisSinceEpoch(0),
                    tz_offset: 0,
                },
            },
        );
        env.add_literal("email", Email("foo@bar".to_owned()));
        env.add_literal("size_hint", (5, None));
        env.add_literal(
            "timestamp",
            Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        );
        env.add_literal(
            "timestamp_range",
            TimestampRange {
                start: Timestamp {
                    timestamp: MillisSinceEpoch(0),
                    tz_offset: 0,
                },
                end: Timestamp {
                    timestamp: MillisSinceEpoch(86_400_000),
                    tz_offset: -60,
                },
            },
        );
        env.add_literal(
            "timestamp_millis",
            Timestamp {
                timestamp: MillisSinceEpoch(1_234),
                tz_offset: 90,
            },
        );

        insta::assert_snapshot!(env.render_ok(r#"json(ascii_bstr)"#), @"[102,111,111]");
        insta::assert_snapshot!(env.render_ok(r#"json('"quoted"')"#), @r#""\"quoted\"""#);
        insta::assert_snapshot!(env.render_ok(r#"json(string_list)"#), @r#"["foo","bar"]"#);
        insta::assert_snapshot!(env.render_ok("json(false)"), @"false");
        insta::assert_snapshot!(env.render_ok("json(42)"), @"42");
        insta::assert_snapshot!(env.render_ok("json(none_i64)"), @"null");
        insta::assert_snapshot!(env.render_ok("json(fs_path)"), @r#""file""#);
        insta::assert_snapshot!(env.render_ok("json(none_fs_path)"), @"null");
        insta::assert_snapshot!(env.render_ok(r#"json(config_value_table)"#), @r#"{"foo":"bar"}"#);
        insta::assert_snapshot!(env.render_ok(r"json(some_cfgval)"), @"1");
        insta::assert_snapshot!(env.render_ok(r"json(none_cfgval)"), @"null");
        insta::assert_snapshot!(env.render_ok("json(email)"), @r#""foo@bar""#);
        insta::assert_snapshot!(
            env.render_ok("json(signature)"),
            @r#"{"name":"Test User","email":"test.user@example.com","timestamp":"1970-01-01T00:00:00+00:00"}"#);
        insta::assert_snapshot!(env.render_ok("json(size_hint)"), @"[5,null]");
        insta::assert_snapshot!(env.render_ok("json(timestamp)"), @r#""1970-01-01T00:00:00+00:00""#);
        insta::assert_snapshot!(
            env.render_ok("json(timestamp_millis)"),
            @r#""1970-01-01T01:30:01.234+01:30""#);
        insta::assert_snapshot!(
            env.render_ok("json(timestamp_range)"),
            @r#"{"start":"1970-01-01T00:00:00+00:00","end":"1970-01-01T23:00:00-01:00"}"#);

        // AnyList is serializable if the inner type is.
        insta::assert_snapshot!(env.render_ok(r#"json(string_list.map(|s| s))"#), @r#"["foo","bar"]"#);
        insta::assert_snapshot!(env.render_ok(r#"json(string_list.map(|s| size_hint))"#), @"[[5,null],[5,null]]");

        // Any is serializable if the inner types are.
        insta::assert_snapshot!(env.render_ok(r#"json(if(true, email, timestamp))"#), @r#""foo@bar""#);
        insta::assert_snapshot!(env.render_ok(r#"json(if(true, size_hint, config_value_table))"#), @"[5,null]");
        // Any Option is serializable as well.
        insta::assert_snapshot!(env.render_ok("json(if(true, some_cfgval, none_fs_path))"), @"1");
        insta::assert_snapshot!(env.render_ok("json(if(false, some_cfgval, none_fs_path))"), @"null");

        // The else case missing does prevents the resulting Any expression
        // from being serializable.
        insta::assert_snapshot!(env.parse_err(r#"json(if(true, email))"#), @"
         --> 1:6
          |
        1 | json(if(true, email))
          |      ^-------------^
          |
          = Expected expression of type `Serialize`, but actual type is `Any`
        ");
        insta::assert_snapshot!(env.parse_err(r#"json(if(false, email))"#), @"
         --> 1:6
          |
        1 | json(if(false, email))
          |      ^--------------^
          |
          = Expected expression of type `Serialize`, but actual type is `Any`
        ");

        // Map literal
        insta::assert_snapshot!(env.render_ok("json({})"), @"{}");
        insta::assert_snapshot!(
            env.render_ok("json({'a' => 'b', 'c' => {'d' => 'e'}})"),
            @r#"{"a":"b","c":{"d":"e"}}"#);
        insta::assert_snapshot!(
            env.render_ok("json({email => size_hint})"),
            @r#"{"foo@bar":[5,null]}"#);

        // Template isn't serializable
        insta::assert_snapshot!(env.parse_err("json({'a' => label('b', 'c')})"), @"
         --> 1:14
          |
        1 | json({'a' => label('b', 'c')})
          |              ^-------------^
          |
          = Expected expression of type `Serialize`, but actual type is `Template`
        ");
    }

    #[test]
    fn test_if_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("foo", "Foo".to_owned());
        env.add_literal("bar", "Bar".to_owned());

        // Method labels
        insta::assert_snapshot!(
            env.render_labels("if(true, foo.first_line(), bar)"), @"<<foo first_line::Foo>>");
        insta::assert_snapshot!(env.render_labels("if(false, foo, bar)"), @"<<bar::Bar>>");
        insta::assert_snapshot!(
            env.render_labels("if(true, if(true, foo, bar), bar)"), @"<<foo::Foo>>");

        // Method labels are stripped on method call
        insta::assert_snapshot!(env.render_labels("if(true, foo, bar).upper()"), @"<<upper::FOO>>");
        insta::assert_snapshot!(
            env.render_labels("if(true, if(true, foo, bar).upper(), bar)"), @"<<upper::FOO>>");
        insta::assert_snapshot!(
            env.render_labels("if(true, if(true, foo, bar).upper(), bar).lower()"), @"<<lower::foo>>");

        insta::assert_snapshot!(env.parse_err("if(true, '0').upper()"), @"
         --> 1:15
          |
        1 | if(true, '0').upper()
          |               ^---^
          |
          = Method `upper` doesn't exist for type `Any`
        ");
        insta::assert_snapshot!(env.parse_err("if(false, 0, 1).upper()"), @"
         --> 1:17
          |
        1 | if(false, 0, 1).upper()
          |                 ^---^
          |
          = Method `upper` doesn't exist for type `Integer`
        ");
        insta::assert_snapshot!(env.parse_err("if(false, 0, 'a').upper()"), @"
         --> 1:19
          |
        1 | if(false, 0, 'a').upper()
          |                   ^---^
          |
          = Method `upper` doesn't exist for type `Any`
        ");
    }

    #[test]
    fn test_try_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("foo", "Foo".to_owned());
        env.add_error::<String>("bad_string", "Bad string");
        env.add_error::<i64>("bad_i64", "Bad i64");
        env.add_error::<SizeHint>("bad_size_hint", "Bad size hint");
        env.add_color("red", crossterm::style::Color::Red);

        insta::assert_snapshot!(env.render_ok("try(bad_string)"), @"<Error: Bad string>");
        insta::assert_snapshot!(env.render_ok("try(bad_string, bad_i64)"), @"<Error: Bad i64>");
        insta::assert_snapshot!(env.render_ok("try('foo', 'bar', bad_string)"), @"foo");
        insta::assert_snapshot!(env.render_ok("try(bad_string, 'foo')"), @"foo");
        insta::assert_snapshot!(env.render_ok("try(bad_string, 'foo', 'bar')"), @"foo");

        // Error from inner template expression
        insta::assert_snapshot!(env.render_ok("try('foo' ++ bad_string, 'bar')"), @"bar");
        insta::assert_snapshot!(
            env.render_ok("try('foo' ++ bad_string, 'bar' ++ bad_i64)"), @"bar<Error: Bad i64>");
        insta::assert_snapshot!(env.render_ok("try(try(bad_string, 'foo'), 'bar')"), @"foo");
        insta::assert_snapshot!(env.render_ok("try(try(bad_string, bad_i64), 'foo')"), @"foo");

        // Colorized output
        insta::assert_snapshot!(
            env.render_labels("try(bad_string, label('red', 'foo'))"), @"[38;5;9m<<red::foo>>[39m");
        insta::assert_snapshot!(
            env.render_labels("try(label('red', 'foo'), bad_string)"), @"[38;5;9m<<red::foo>>[39m");

        // Method labels
        insta::assert_snapshot!(
            env.render_labels("try(foo.first_line(), bad_string)"), @"<<foo first_line::Foo>>");
        insta::assert_snapshot!(env.render_labels("try(bad_i64, foo, foo)"), @"<<foo::Foo>>");
        insta::assert_snapshot!(env.render_labels("try(bad_string, foo).upper()"), @"<<upper::FOO>>");

        // Serialize
        insta::assert_snapshot!(env.render_ok("json(try(bad_string, 'foo'))"), @r#""foo""#);
        insta::assert_snapshot!(env.render_ok("json(try('foo', bad_string))"), @r#""foo""#);
        insta::assert_snapshot!(env.render_ok("json(try(bad_string, bad_i64, 0, ''))"), @"0");

        // No arguments
        insta::assert_snapshot!(env.parse_err("try()"), @"
         --> 1:5
          |
        1 | try()
          |     ^
          |
          = Function `try`: Expected at least 1 arguments
        ");

        // Parse error in arguments
        insta::assert_snapshot!(env.parse_err("try('foo' == 0, '')"), @"
         --> 1:5
          |
        1 | try('foo' == 0, '')
          |     ^--------^
          |
          = Cannot compare expressions of type `String` and `Integer`
        ");

        // Unsupported type in error arguments
        insta::assert_snapshot!(env.parse_err("json(try('foo' ++ bad_string, ''))"), @"
         --> 1:6
          |
        1 | json(try('foo' ++ bad_string, ''))
          |      ^--------------------------^
          |
          = Expected expression of type `Serialize`, but actual type is `Template`
        ");
        insta::assert_snapshot!(env.parse_err("try(bad_size_hint, '')"), @"
         --> 1:1
          |
        1 | try(bad_size_hint, '')
          | ^--------------------^
          |
          = Expected expression of type `Template`, but actual type is `Any`
        ");
    }

    #[test]
    fn test_coalesce_function() {
        let mut env = TestTemplateEnv::new();
        env.add_error::<String>("bad_string", "Bad");
        env.add_literal("empty_string", "".to_owned());
        env.add_literal("non_empty_string", "a".to_owned());

        insta::assert_snapshot!(env.render_ok(r#"coalesce()"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"coalesce("")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"coalesce("", "a", "", "b")"#), @"a");
        insta::assert_snapshot!(
            env.render_ok(r#"coalesce(empty_string, "", non_empty_string)"#), @"a");

        // "false" is not empty
        insta::assert_snapshot!(env.render_ok(r#"coalesce(false, true)"#), @"false");

        // Error is not empty
        insta::assert_snapshot!(env.render_ok(r#"coalesce(bad_string, "a")"#), @"<Error: Bad>");
        // but can be short-circuited
        insta::assert_snapshot!(env.render_ok(r#"coalesce("a", bad_string)"#), @"a");

        // Keyword arguments are rejected.
        insta::assert_snapshot!(env.parse_err(r#"coalesce("a", value2="b")"#), @r#"
         --> 1:15
          |
        1 | coalesce("a", value2="b")
          |               ^--------^
          |
          = Function `coalesce`: Unexpected keyword arguments
        "#);
    }

    #[test]
    fn test_concat_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("empty", true);
        env.add_literal("hidden", false);
        env.add_color("empty", crossterm::style::Color::DarkGreen);
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);

        insta::assert_snapshot!(env.render_ok(r#"concat()"#), @"");
        insta::assert_snapshot!(
            env.render_ok(r#"concat(hidden, empty)"#),
            @"false[38;5;2mtrue[39m");
        insta::assert_snapshot!(
            env.render_ok(r#"concat(label("error", ""), label("warning", "a"), "b")"#),
            @"[38;5;3ma[39mb");

        // Keyword arguments are rejected.
        insta::assert_snapshot!(env.parse_err(r#"concat("a", value2="b")"#), @r#"
         --> 1:13
          |
        1 | concat("a", value2="b")
          |             ^--------^
          |
          = Function `concat`: Unexpected keyword arguments
        "#);
    }

    #[test]
    fn test_join_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("description", "".to_owned());
        env.add_literal("empty", true);
        env.add_literal("hidden", false);
        env.add_color("empty", crossterm::style::Color::DarkGreen);
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);

        // Template literals.
        insta::assert_snapshot!(env.render_ok(r#"join(",")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "a")"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "a", "b")"#), @"a,b");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "a", "", "b")"#), @"a,,b");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "a", "b", "")"#), @"a,b,");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "", "a", "b")"#), @",a,b");
        insta::assert_snapshot!(
            env.render_ok(r#"join("--", 1, "", true, "test", "")"#),
            @"1----true--test--");

        // Separator is required.
        insta::assert_snapshot!(env.parse_err(r#"join()"#), @"
         --> 1:6
          |
        1 | join()
          |      ^
          |
          = Function `join`: Expected at least 1 arguments
        ");

        // Labeled.
        insta::assert_snapshot!(
            env.render_ok(r#"join(",", label("error", ""), label("warning", "a"), "b")"#),
            @",[38;5;3ma[39m,b");
        insta::assert_snapshot!(
            env.render_ok(
                r#"join(label("empty", "<>"), label("error", "a"), label("warning", ""), "b")"#),
            @"[38;5;1ma[38;5;2m<><>[39mb");

        // List template.
        insta::assert_snapshot!(env.render_ok(r#"join(",", "a", ("" ++ ""))"#), @"a,");
        insta::assert_snapshot!(env.render_ok(r#"join(",", "a", ("" ++ "b"))"#), @"a,b");

        // Nested.
        insta::assert_snapshot!(
            env.render_ok(r#"join(",", "a", join("|", "", ""))"#), @"a,|");
        insta::assert_snapshot!(
            env.render_ok(r#"join(",", "a", join("|", "b", ""))"#), @"a,b|");
        insta::assert_snapshot!(
            env.render_ok(r#"join(",", "a", join("|", "b", "c"))"#), @"a,b|c");

        // Keywords.
        insta::assert_snapshot!(
            env.render_ok(r#"join(",", hidden, description, empty)"#),
            @"false,,[38;5;2mtrue[39m");
        insta::assert_snapshot!(
            env.render_ok(r#"join(hidden, "X", "Y", "Z")"#),
            @"XfalseYfalseZ");
        insta::assert_snapshot!(
            env.render_ok(r#"join(hidden, empty)"#),
            @"[38;5;2mtrue[39m");

        // Keyword arguments are rejected.
        insta::assert_snapshot!(env.parse_err(r#"join(",", "a", arg="b")"#), @r#"
         --> 1:16
          |
        1 | join(",", "a", arg="b")
          |                ^-----^
          |
          = Function `join`: Unexpected keyword arguments
        "#);

        // only size hints cannot be templated / joined
        env.add_literal("str_list", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_literal("none_int", None::<i64>);
        env.add_literal("some_int", Some(67));
        env.add_literal("cfg_val", new_config_table([("foo", "bar")]));
        env.add_literal("email", Email("me@example.com".to_owned()));
        env.add_literal("signature", new_signature("User", "user@example.com"));
        env.add_literal("size_hint", (10, None));
        env.add_literal("timestamp", new_timestamp(0, 0));
        env.add_literal(
            "timestamp_range",
            TimestampRange {
                start: new_timestamp(0, 0),
                end: new_timestamp(0, 0),
            },
        );
        insta::assert_snapshot!(
            env.render_ok("join('|', str_list, 42, none_int, some_int)"),
            @"foo bar|42||67");
        insta::assert_snapshot!(
            env.render_ok("join('|', cfg_val, email, signature, if(true, 42), if(false, 42))"),
            @r#"{ foo = "bar" }|me@example.com|User <user@example.com>|42|"#);
        insta::assert_snapshot!(
            env.render_ok("join('|', timestamp, timestamp_range, str_list.map(|x| x))"),
            @"1970-01-01 00:00:00.000 +00:00|1970-01-01 00:00:00.000 +00:00 - 1970-01-01 00:00:00.000 +00:00|foo bar");
        assert_matches!(
            env.parse_err_kind("join('|', size_hint)"),
            TemplateParseErrorKind::Expression(_)
        );
    }

    #[test]
    fn test_separate_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("description", "".to_owned());
        env.add_literal("empty", true);
        env.add_literal("hidden", false);
        env.add_color("empty", crossterm::style::Color::DarkGreen);
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("warning", crossterm::style::Color::DarkYellow);

        insta::assert_snapshot!(env.render_ok(r#"separate(" ")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "a")"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "a", "b")"#), @"a b");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "a", "", "b")"#), @"a b");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "a", "b", "")"#), @"a b");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "", "a", "b")"#), @"a b");

        // Labeled
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", label("error", ""), label("warning", "a"), "b")"#),
            @"[38;5;3ma[39m b");

        // List template
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "a", ("" ++ ""))"#), @"a");
        insta::assert_snapshot!(env.render_ok(r#"separate(" ", "a", ("" ++ "b"))"#), @"a b");

        // Nested separate
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", separate("|", "", ""))"#), @"a");
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", separate("|", "b", ""))"#), @"a b");
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", separate("|", "b", "c"))"#), @"a b|c");

        // Conditional template
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", if(true, ""))"#), @"a");
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", if(true, "", "f"))"#), @"a");
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", if(false, "t"))"#), @"a");
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", if(false, "t", ""))"#), @"a");
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", "a", if(true, "t", "f"))"#), @"a t");

        // Separate keywords
        insta::assert_snapshot!(
            env.render_ok(r#"separate(" ", hidden, description, empty)"#),
            @"false [38;5;2mtrue[39m");

        // Keyword as separator
        insta::assert_snapshot!(
            env.render_ok(r#"separate(hidden, "X", "Y", "Z")"#),
            @"XfalseYfalseZ");

        // Keyword arguments are rejected.
        insta::assert_snapshot!(env.parse_err(r#"separate(" ", "a", value2="b")"#), @r#"
         --> 1:20
          |
        1 | separate(" ", "a", value2="b")
          |                    ^--------^
          |
          = Function `separate`: Unexpected keyword arguments
        "#);
    }

    #[test]
    fn test_surround_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("lt", "<".to_owned());
        env.add_literal("gt", ">".to_owned());
        env.add_literal("content", "content".to_owned());
        env.add_literal("empty_content", "".to_owned());
        env.add_color("error", crossterm::style::Color::DarkRed);
        env.add_color("paren", crossterm::style::Color::Cyan);

        insta::assert_snapshot!(env.render_ok(r#"surround("{", "}", "")"#), @"");
        insta::assert_snapshot!(env.render_ok(r#"surround("{", "}", "a")"#), @"{a}");

        // Labeled
        insta::assert_snapshot!(
            env.render_ok(
                r#"surround(label("paren", "("), label("paren", ")"), label("error", "a"))"#),
            @"[38;5;14m([38;5;1ma[38;5;14m)[39m");

        // Keyword
        insta::assert_snapshot!(
            env.render_ok(r#"surround(lt, gt, content)"#),
            @"<content>");
        insta::assert_snapshot!(
            env.render_ok(r#"surround(lt, gt, empty_content)"#),
            @"");

        // Conditional template as content
        insta::assert_snapshot!(
            env.render_ok(r#"surround(lt, gt, if(empty_content, "", "empty"))"#),
            @"<empty>");
        insta::assert_snapshot!(
            env.render_ok(r#"surround(lt, gt, if(empty_content, "not empty", ""))"#),
            @"");
    }

    #[test]
    fn test_config_function() {
        use jj_lib::config::ConfigLayer;
        use jj_lib::config::ConfigSource;

        let mut config = StackedConfig::with_defaults();
        config
            .add_layer(ConfigLayer::parse(ConfigSource::User, "user.name = 'Test User'").unwrap());
        config.add_layer(
            ConfigLayer::parse(ConfigSource::User, "user.email = 'test@example.com'").unwrap(),
        );

        let mut env = TestTemplateEnv::with_config(config);

        // valid config path
        insta::assert_snapshot!(env.render_ok(r#"config("user.name")"#), @"'Test User'");
        insta::assert_snapshot!(env.render_ok(r#"config("user.email")"#), @"'test@example.com'");
        insta::assert_snapshot!(env.render_ok(r#"config("user")"#), @"{ email = 'test@example.com', name = 'Test User' }");

        // nonexistent config path
        insta::assert_snapshot!(env.render_ok(r#"config("non.existent")"#), @"");

        // conditional on config path existence
        insta::assert_snapshot!(env.render_ok(r#"if(config("user.name"), "yes", "no")"#), @"yes");
        insta::assert_snapshot!(env.render_ok(r#"if(config("non.existent"), "yes", "no")"#), @"no");

        // malformed config path
        env.add_alias("bad_config_name", "'user|name'");
        insta::assert_snapshot!(env.parse_err("config(bad_config_name)"), @"
         --> 1:8
          |
        1 | config(bad_config_name)
          |        ^-------------^
          |
          = In alias `bad_config_name`
         --> 1:1
          |
        1 | 'user|name'
          | ^---------^
          |
          = Failed to parse config name
        TOML parse error at line 1, column 5
          |
        1 | user|name
          |     ^
        invalid unquoted key, expected letters, numbers, `-`, `_`
        ");

        // lookup at parse time
        env.add_alias("config_key", r#""name""#);
        insta::assert_snapshot!(env.render_ok(r#"config("user." ++ "name")"#), @"'Test User'");
        insta::assert_snapshot!(env.render_ok(r#"config("us" ++ "er")"#), @"{ email = 'test@example.com', name = 'Test User' }");
        insta::assert_snapshot!(env.render_ok(r#"config("user." ++ config_key)"#), @"'Test User'");

        // invalid expression
        insta::assert_snapshot!(env.parse_err(r#"config("user." ++)"#), @r#"
         --> 1:18
          |
        1 | config("user." ++)
          |                  ^---
          |
          = expected <expression>
        "#);
        insta::assert_snapshot!(env.parse_err(r#"config("user|" ++ "name")"#), @r#"
         --> 1:8
          |
        1 | config("user|" ++ "name")
          |        ^---------------^
          |
          = Failed to parse config name
        TOML parse error at line 1, column 5
          |
        1 | user|name
          |     ^
        invalid unquoted key, expected letters, numbers, `-`, `_`
        "#);
        insta::assert_snapshot!(env.parse_err(r#"config(invalid)"#), @"
         --> 1:8
          |
        1 | config(invalid)
          |        ^-----^
          |
          = Keyword `invalid` doesn't exist
        ");

        // dynamic lookup using a keyword that depends on runtime context
        env.add_dynamic_literal("dyn_config_name", "user.name".to_owned());
        insta::assert_snapshot!(
            env.render_ok(r#"config(dyn_config_name)"#), @"'Test User'"
        );

        // dynamic lookup with nonexistent path
        env.add_dynamic_literal("dyn_missing", "non.existent".to_owned());
        insta::assert_snapshot!(env.render_ok(r#"config(dyn_missing)"#), @"");

        // dynamic lookup with invalid config path at runtime
        env.add_dynamic_literal("dyn_bad_path", "user|name".to_owned());
        insta::assert_snapshot!(env.render_ok(r#"config(dyn_bad_path)"#), @"
        <Error: TOML parse error at line 1, column 5
          |
        1 | user|name
          |     ^
        invalid unquoted key, expected letters, numbers, `-`, `_`
        >
        ");

        // dynamic lookup where name expression itself fails at runtime
        env.add_error::<String>("bad_string", "Bad");
        insta::assert_snapshot!(env.render_ok(r#"config(bad_string)"#), @"<Error: Bad>");
    }

    #[test]
    fn test_any_type() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("size_hint", (5, None));
        env.add_literal("size_hint_2", (10, None));
        env.add_literal("words", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_color("red", crossterm::style::Color::Red);

        // If requires both halves of the statement to support the trait.
        insta::assert_snapshot!(
            env.render_labels(r#"if(true, label("red", "a"), "b")"#), @"[38;5;9m<<red::a>>[39m");
        insta::assert_snapshot!(
            env.render_labels(r#"if(false, label("red", "a"), "b")"#), @"b");
        insta::assert_snapshot!(env.render_ok(r#"json(if(true, size_hint, size_hint_2))"#), @"[5,null]");
        insta::assert_snapshot!(env.render_ok(r#"json(if(false, size_hint, size_hint_2))"#), @"[10,null]");

        // If one of the cases does not support Template/Serialize, fail even if
        // that case isn't selected.
        insta::assert_snapshot!(env.parse_err(r#"if(true, label("red", "a"), size_hint)"#), @r#"
         --> 1:29
          |
        1 | if(true, label("red", "a"), size_hint)
          |                             ^-------^
          |
          = Expected expression of type `Template`, but actual type is `SizeHint`
        "#);
        insta::assert_snapshot!(env.parse_err(r#"json(if(true, size_hint, label("red", "a")))"#), @r#"
         --> 1:15
          |
        1 | json(if(true, size_hint, label("red", "a")))
          |               ^-------^
          |
          = Expected expression of type `Template`, but actual type is `SizeHint`
        "#);

        // The `join` method should not be available on `Any`.
        insta::assert_snapshot!(env.parse_err(r#"if(true,words,size_hint).join(", ")"#), @r#"
         --> 1:26
          |
        1 | if(true,words,size_hint).join(", ")
          |                          ^--^
          |
          = Method `join` doesn't exist for type `Any`
        "#);
    }

    #[test]
    fn test_any_list_type() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("words", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_literal("size_hint", (10, None));
        env.add_literal(
            "unserializable",
            RegexCaptures::new(vec![], vec![], HashMap::new()),
        );
        env.add_color("red", crossterm::style::Color::Red);

        // Map items are not required to implement both Template and Serialize.
        insta::assert_snapshot!(env.render_labels(
            r#"words.map(|x| label("red", x))"#),
            @"[38;5;9m<<words map red::foo>>[39m<<words map:: >>[38;5;9m<<words map red::bar>>[39m");
        insta::assert_snapshot!(env.render_labels(
            r#"words.map(|x| label("red", x)).join(",")"#),
            @"[38;5;9m<<words map join red::foo>>[39m<<words map join::,>>[38;5;9m<<words map join red::bar>>[39m");
        insta::assert_snapshot!(env.render_ok(
            r#"json(words.map(|x| size_hint))"#),
            @"[[10,null],[10,null]]");

        // Method labels in map-joined items.
        insta::assert_snapshot!(env.render_labels(
            "words.map(|x| x.upper()).join(',')"),
            @"<<words map join upper::FOO>><<words map join::,>><<words map join upper::BAR>>");
        insta::assert_snapshot!(env.render_labels(
            "if(true, words.map(|x| x.upper()), words.map(|x| x.lower())).join(',')"),
            @"<<join upper::FOO>><<join::,>><<join upper::BAR>>");

        // Any type can still be formatted and serialized with its item type.
        insta::assert_snapshot!(env.render_labels(
            "if(true, words.map(|x| x.upper()), words.map(|x| x == 'foo'))"),
            @"<<words map upper::FOO>><<words map:: >><<words map upper::BAR>>");
        insta::assert_snapshot!(env.render_ok(
            "json(if(false, words.map(|x| size_hint), words.map(|x| x == 'foo')))"),
            @"[true,false]");

        // Nested list.
        insta::assert_snapshot!(env.render_ok(
            r#"json("a\nb".lines().map(|l| stringify(l ++ "\n" ++ l.upper()).lines().map(|l| l.lines())))"#),
            @r#"[[["a"],["A"]],[["b"],["B"]]]"#);
        insta::assert_snapshot!(env.render_ok(
            r#"json("a\nb".lines().map(|l| l.lines().map(|l| if(l == "a", l, l.len()))))"#),
            @r#"[["a"],[1]]"#);

        // You cannot use the result if when the trait is not implemented.
        insta::assert_snapshot!(env.parse_err(r#"words.map(|x| size_hint)"#), @"
         --> 1:1
          |
        1 | words.map(|x| size_hint)
          | ^----------------------^
          |
          = Expected expression of type `Template`, but actual type is `AnyList`
        ");
        insta::assert_snapshot!(env.parse_err(r#"words.map(|x| size_hint).join(",")"#), @r#"
         --> 1:26
          |
        1 | words.map(|x| size_hint).join(",")
          |                          ^--^
          |
          = Expected expression of type `Template`, but actual type is `SizeHint`
        "#);
        insta::assert_snapshot!(env.parse_err(r#"json(words.map(|x| label("red", x)))"#), @r#"
         --> 1:6
          |
        1 | json(words.map(|x| label("red", x)))
          |      ^----------------------------^
          |
          = Expected expression of type `Serialize`, but actual type is `AnyList`
        "#);
        insta::assert_snapshot!(env.parse_err("json(words.map(|x| unserializable))"), @"
         --> 1:6
          |
        1 | json(words.map(|x| unserializable))
          |      ^---------------------------^
          |
          = Expected expression of type `Serialize`, but actual type is `AnyList`
        ");
    }

    #[test]
    fn test_with_function() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("author", new_signature("Test Author", "author@example.com"));
        env.add_literal(
            "committer",
            new_signature("Test Committer", "committer@example.com"),
        );
        env.add_literal("words", vec!["foo".to_owned(), "bar".to_owned()]);
        env.add_color("author email", crossterm::style::Color::Cyan);
        env.add_color("author email local", crossterm::style::Color::Blue);
        env.add_color("committer email", crossterm::style::Color::Magenta);

        // Single binding.
        insta::assert_snapshot!(env.render_ok("with(1 + 2, |x| x * 3)"), @"9");

        // Multiple bindings.
        insta::assert_snapshot!(
            env.render_ok(r#"with("hello", "world", |a, b| a ++ " " ++ b)"#),
            @"hello world");

        // Preserves static types and color labels of bound variables.
        insta::assert_snapshot!(
            env.render_labels(r#"with(author, |a| a.name() ++ " <" ++ a.email().local() ++ ">")"#),
            @"<<author name::Test Author>> <[38;5;12m<<author email local::author>>[39m>");
        insta::assert_snapshot!(
            env.render_labels("with(author.email().local(), |l| l)"),
            @"[38;5;12m<<author email local::author>>[39m");
        insta::assert_snapshot!(
            env.render_labels(
                r#"with(author.email(), committer.email(), |author_email, committer_email|
                    if(author_email == committer_email,
                        author_email,
                        author_email ++ "\n" ++ committer_email
                    )
                )"#),
            @"
        [38;5;12m<<author email local::author>>[38;5;14m<<author email::@>><<author email domain::example.com>>[39m
        [38;5;13m<<committer email local::committer>><<committer email::@>><<committer email domain::example.com>>[39m
        ");

        // Method call on output.
        insta::assert_snapshot!(
            env.render_labels("with(author, |a| a.email()).local()"),
            @"<<local::author>>");

        // Nested `with`.
        insta::assert_snapshot!(
            env.render_ok(r#"with("hello", |a| with(a.upper(), |b| a ++ " " ++ b))"#),
            @"hello HELLO");
        // Names in inner `with` shadow any outer ones.
        insta::assert_snapshot!(
            env.render_ok("with(1, |x| with(x + 1, |x| with(x * 10, |x| x)))"),
            @"20");
        insta::assert_snapshot!(
            env.render_ok("with(1, |x| with(5, |x| x) ++ x)"),
            @"51");

        // Binding names do not collide with function names.
        insta::assert_snapshot!(env.render_ok("with(1, |with| with)"), @"1");
        insta::assert_snapshot!(
            env.render_ok("with(1, |with| with(5, |a| with ++ a))"),
            @"15");
        insta::assert_snapshot!(
            env.render_ok("with(1, |json| json ++ json(1))"),
            @"11");

        // Interaction with template aliases.
        env.add_alias("add_one(n)", "n + 1");
        env.add_alias("use_x", "x * 2");
        env.add_alias("double_lambda", "|x| x * 2");
        insta::assert_snapshot!(
            env.render_ok("with(5, |x| add_one(x))"),
            @"6");
        insta::assert_snapshot!(
            env.parse_err("with(5, |x| use_x)"),
            @r#"
             --> 1:13
              |
            1 | with(5, |x| use_x)
              |             ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x * 2
              | ^
              |
              = Keyword `x` doesn't exist (cannot reference outer lambda parameter `x` inside alias)
            "#);
        insta::assert_snapshot!(
            env.render_ok("with(5, double_lambda)"),
            @"10");

        // Interaction with `.map()` lambdas.
        insta::assert_snapshot!(
            env.render_ok(r#"with(":", |sep| words.map(|w| w ++ sep ++ w).join(", "))"#),
            @"foo:foo, bar:bar");
        insta::assert_snapshot!(
            env.render_ok(r#"words.map(|w| with(w.upper(), |u| w ++ "=" ++ u)).join(", ")"#),
            @"foo=FOO, bar=BAR");
        insta::assert_snapshot!(
            env.render_ok(r#"words.map(|w| with(1, |w| w)).join(", ")"#),
            @"1, 1");

        // Works with `Template`, `Any`, `AnyList`, and `json()` serialization.
        insta::assert_snapshot!(
            env.render_ok(r#"with("a" ++ "b", |t| t ++ " " ++ t)"#),
            @"ab ab");
        insta::assert_snapshot!(
            env.render_ok(r#"with(if(true, "yes", "no"), |v| v)"#),
            @"yes");
        insta::assert_snapshot!(
            env.render_ok(r#"with(words.map(|w| w.upper()), |list| list.join("-"))"#),
            @"FOO-BAR");
        insta::assert_snapshot!(
            env.render_ok(r#"with(author.name(), |n| json({"name" => n}))"#),
            @r#"{"name":"Test Author"}"#);
        insta::assert_snapshot!(
            env.render_ok(r#"json(with(author.name(), |n| n))"#),
            @r#""Test Author""#);

        // Unused bindings are still type-checked.
        insta::assert_snapshot!(env.parse_err("with(unknown_keyword, |unused| 1)"), @r#"
         --> 1:6
          |
        1 | with(unknown_keyword, |unused| 1)
          |      ^-------------^
          |
          = Keyword `unknown_keyword` doesn't exist
        "#);

        // Lambdas cannot be bound to variables, and variables cannot be called as functions.
        env.add_alias("id_lambda", "|y| y");
        insta::assert_snapshot!(env.parse_err("with(|y| y, |x| words.map(x))"), @r#"
         --> 1:6
          |
        1 | with(|y| y, |x| words.map(x))
          |      ^---^
          |
          = Lambda cannot be defined here
        "#);
        insta::assert_snapshot!(env.parse_err("with(id_lambda, |x| words.map(x))"), @r#"
         --> 1:6
          |
        1 | with(id_lambda, |x| words.map(x))
          |      ^-------^
          |
          = In alias `id_lambda`
         --> 1:1
          |
        1 | |y| y
          | ^---^
          |
          = Lambda cannot be defined here
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, |x| x(2))"), @r#"
         --> 1:13
          |
        1 | with(1, |x| x(2))
          |             ^
          |
          = Function `x` doesn't exist
        "#);

        // Error cases.
        insta::assert_snapshot!(env.parse_err("with()"), @r#"
         --> 1:6
          |
        1 | with()
          |      ^
          |
          = Function `with`: Expected at least 2 arguments
        "#);
        insta::assert_snapshot!(env.parse_err("with(|| 1)"), @r#"
         --> 1:6
          |
        1 | with(|| 1)
          |      ^--^
          |
          = Function `with`: Expected at least 2 arguments
        "#);
        insta::assert_snapshot!(env.parse_err("with(1)"), @r#"
         --> 1:6
          |
        1 | with(1)
          |      ^
          |
          = Function `with`: Expected at least 2 arguments
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, 2)"), @r#"
         --> 1:9
          |
        1 | with(1, 2)
          |         ^
          |
          = Expected lambda expression
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, || 2)"), @r#"
         --> 1:10
          |
        1 | with(1, || 2)
          |          ^
          |
          = Expected 1 lambda parameters
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, 2, |x| x)"), @r#"
         --> 1:13
          |
        1 | with(1, 2, |x| x)
          |             ^
          |
          = Expected 2 lambda parameters
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, |x, y| x)"), @r#"
         --> 1:10
          |
        1 | with(1, |x, y| x)
          |          ^--^
          |
          = Expected 1 lambda parameters
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, 2, |x, x| x)"), @r#"
         --> 1:13
          |
        1 | with(1, 2, |x, x| x)
          |             ^--^
          |
          = Redefinition of function parameter
        "#);
        insta::assert_snapshot!(env.parse_err("with(x, |x| x)"), @r#"
         --> 1:6
          |
        1 | with(x, |x| x)
          |      ^
          |
          = Keyword `x` doesn't exist
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, x, |x, y| x + y)"), @r#"
         --> 1:9
          |
        1 | with(1, x, |x, y| x + y)
          |         ^
          |
          = Keyword `x` doesn't exist
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, |x| x) ++ x"), @r#"
         --> 1:19
          |
        1 | with(1, |x| x) ++ x
          |                   ^
          |
          = Keyword `x` doesn't exist
        "#);
        insta::assert_snapshot!(env.parse_err("with(1, body=|x| x)"), @r#"
         --> 1:9
          |
        1 | with(1, body=|x| x)
          |         ^--------^
          |
          = Function `with`: Unexpected keyword arguments
        "#);
    }

    #[test]
    fn test_alias_and_lambda_scoping() {
        let mut env = TestTemplateEnv::new();
        env.add_literal("empty", true);
        env.add_literal("words", vec!["foo".to_owned(), "bar".to_owned()]);

        // Direct lambda parameter vs. global symbol alias and function alias
        // parameter.
        env.add_alias("sym", "'alias'");
        env.add_alias("map_sym(sym)", r#""a\nb\nc".lines().map(|sym| sym) ++ sym"#);
        env.add_alias("num", "10");
        // Lambda parameters shadow global aliases inside the lambda body.
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|sym| sym) ++ sym"#),
            // -> "a\nb\nc".lines().map(|sym| sym) ++ 'alias'
            @"a b calias");
        // The inner lambda parameter shadows the function alias parameter.
        insta::assert_snapshot!(
            env.render_ok(r#"map_sym("arg")"#),
            // -> "a\nb\nc".lines().map(|sym| sym) ++ "arg"
            @"a b carg");
        // The lambda parameter shadows the global alias.
        insta::assert_snapshot!(
            env.render_ok("with(num + 1, |num| num)"),
            // -> with(10 + 1, |num| num)
            // -> with(11, |num| num)
            @"11");

        // Template aliases are lexically scoped and cannot see outer lambda
        // parameters from the call site, while implicit 0-arg keywords on
        // `self` and the alias' own parameters remain accessible.
        env.add_alias("use_x", "x");
        env.add_alias("use_x_fn(a)", "x ++ a");
        env.add_alias("use_empty", "empty");
        env.add_alias("override_x_fn(x)", "x");
        insta::assert_snapshot!(
            env.parse_err(r#""a\nb\nc".lines().map(|x| use_x)"#),
            @r#"
             --> 1:27
              |
            1 | "a\nb\nc".lines().map(|x| use_x)
              |                           ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist (cannot reference outer lambda parameter `x` inside alias)
            "#);
        insta::assert_snapshot!(
            env.parse_err(r#""a\nb\nc".lines().map(|x| use_x_fn("!"))"#),
            @r#"
             --> 1:27
              |
            1 | "a\nb\nc".lines().map(|x| use_x_fn("!"))
              |                           ^-----------^
              |
              = In alias `use_x_fn(a)`
             --> 1:1
              |
            1 | x ++ a
              | ^
              |
              = Keyword `x` doesn't exist (cannot reference outer lambda parameter `x` inside alias)
            "#);
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|empty| use_empty) ++ use_empty"#),
            // -> "a\nb\nc".lines().map(|empty2| empty) ++ empty
            // The lambda parameter is marked as `empty2` here. It's actually
            // called `empty`, but it doesn't leak into `use_empty`, so `empty`
            // in the lambda body uses the implicit 0-arg keyword instead.
            // -> "a\nb\nc".lines().map(|empty2| true) ++ true
            @"true true truetrue");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|x| override_x_fn("arg"))"#),
            // -> "a\nb\nc".lines().map(|x| "arg")
            @"arg arg arg");

        // Function/pattern alias parameters and lambda parameters do not leak
        // into nested aliases. Outer lambda parameters get a tailored error
        // message, while outer function and pattern alias parameters get the
        // regular unknown-keyword error (we do not track alias parameters).
        env.add_alias("override_then_use_x(x)", "x ++ ':' ++ use_x");
        env.add_alias("override_then_use_x_pat:x", "x ++ ':' ++ use_x");
        insta::assert_snapshot!(
            env.parse_err(r#"override_then_use_x("arg")"#),
            // -> "arg" ++ ':' ++ use_x
            // -> "arg" ++ ':' ++ x
            @r#"
             --> 1:1
              |
            1 | override_then_use_x("arg")
              | ^------------------------^
              |
              = In alias `override_then_use_x(x)`
             --> 1:13
              |
            1 | x ++ ':' ++ use_x
              |             ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist
            "#);
        insta::assert_snapshot!(
            env.parse_err(r#"override_then_use_x_pat:"arg""#),
            // -> "arg" ++ ':' ++ use_x
            // -> "arg" ++ ':' ++ x
            @r#"
             --> 1:1
              |
            1 | override_then_use_x_pat:"arg"
              | ^---------------------------^
              |
              = In alias `override_then_use_x_pat:x`
             --> 1:13
              |
            1 | x ++ ':' ++ use_x
              |             ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist
            "#);
        insta::assert_snapshot!(
            env.parse_err(r#"with("outer", |x| override_then_use_x("arg"))"#),
            @r#"
             --> 1:19
              |
            1 | with("outer", |x| override_then_use_x("arg"))
              |                   ^------------------------^
              |
              = In alias `override_then_use_x(x)`
             --> 1:13
              |
            1 | x ++ ':' ++ use_x
              |             ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist (cannot reference outer lambda parameter `x` inside alias)
            "#);
        insta::assert_snapshot!(
            env.parse_err(r#"with("outer", |x| override_then_use_x_pat:"arg")"#),
            @r#"
             --> 1:19
              |
            1 | with("outer", |x| override_then_use_x_pat:"arg")
              |                   ^---------------------------^
              |
              = In alias `override_then_use_x_pat:x`
             --> 1:13
              |
            1 | x ++ ':' ++ use_x
              |             ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist (cannot reference outer lambda parameter `x` inside alias)
            "#);

        // Passing an alias as an argument to another alias evaluates it in the
        // caller's scope, not the callee's internal lambda scope.
        env.add_alias("with_x(body)", r#"with("inner", |x| body)"#);
        insta::assert_snapshot!(
            env.parse_err("with_x(use_x)"),
            @r#"
             --> 1:1
              |
            1 | with_x(use_x)
              | ^-----------^
              |
              = In alias `with_x(body)`
             --> 1:19
              |
            1 | with("inner", |x| body)
              |                   ^--^
              |
              = In function parameter `body`
             --> 1:8
              |
            1 | with_x(use_x)
              |        ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist
            "#);
        insta::assert_snapshot!(
            env.parse_err(r#"with("outer", |x| with_x(use_x))"#),
            @r#"
             --> 1:19
              |
            1 | with("outer", |x| with_x(use_x))
              |                   ^-----------^
              |
              = In alias `with_x(body)`
             --> 1:19
              |
            1 | with("inner", |x| body)
              |                   ^--^
              |
              = In function parameter `body`
             --> 1:26
              |
            1 | with("outer", |x| with_x(use_x))
              |                          ^---^
              |
              = In alias `use_x`
             --> 1:1
              |
            1 | x
              | ^
              |
              = Keyword `x` doesn't exist (cannot reference outer lambda parameter `x` inside alias)
            "#);

        // Alias referencing a global symbol alias inside a lambda, including
        // when an intermediate alias parameter has the same name.
        env.add_alias("use_sym", "sym");
        env.add_alias("use_sym_fn(a)", "sym ++ a");
        env.add_alias("override_then_use_sym(sym)", "sym ++ ':' ++ use_sym");
        insta::assert_snapshot!(
            env.render_ok(r#"override_then_use_sym("arg")"#),
            // -> "arg" ++ ':' ++ use_sym
            // -> "arg" ++ ':' ++ sym
            // -> "arg" ++ ':' ++ 'alias'
            @"arg:alias");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|sym| use_sym)"#),
            // -> "a\nb\nc".lines().map(|sym| sym)
            // -> "a\nb\nc".lines().map(|sym| 'alias')
            @"alias alias alias");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|sym| use_sym_fn("!"))"#),
            // -> "a\nb\nc".lines().map(|sym| sym ++ "!")
            // -> "a\nb\nc".lines().map(|sym| 'alias' ++ "!")
            @"alias! alias! alias!");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|sym| override_then_use_sym("arg"))"#),
            // -> "a\nb\nc".lines().map(|sym| "arg" ++ ':' ++ use_sym)
            // -> "a\nb\nc".lines().map(|sym| "arg" ++ ':' ++ sym)
            // -> "a\nb\nc".lines().map(|sym| "arg" ++ ':' ++ 'alias')
            @"arg:alias arg:alias arg:alias");

        // Function alias arguments preserve their caller's scope, so internal
        // lambdas inside the alias do not capture caller variables or keywords.
        env.add_alias("append_each(list, suffix)", "list.map(|x| x ++ suffix)");
        env.add_alias(
            "tag_each(list, text)",
            r#"list.map(|empty| empty ++ ":" ++ text)"#,
        );
        env.add_alias("make_adder(n)", "|x| x + n");
        env.add_alias("apply_adder(m)", "with(5, make_adder(m))");
        insta::assert_snapshot!(
            env.render_ok(r#"with("!", |x| append_each(words, x))"#),
            // -> with("!", |x| words.map(|x2| x2 ++ x))
            // The lambda parameter in `append_each` is marked as `x2` here. The
            // caller variable comes through the alias parameter but is not
            // captured by the inner lambda.
            // -> with("!", |x| ["foo", "bar"].map(|x2| x2 ++ x))
            // -> ["foo", "bar"].map(|x2| x2 ++ "!")
            @"foo! bar!");
        insta::assert_snapshot!(
            env.render_ok(r#"with("!", |x| with(x, |suffix| words.map(|x| x ++ suffix)))"#),
            // -> with("!", |x| with(x, |suffix| ["foo", "bar"].map(|x| x ++ suffix)))
            // Evaluating the outer `with` does not substitute `x` inside the
            // inner lambda.
            // -> with("!", |suffix| ["foo", "bar"].map(|x| x ++ suffix))
            // -> ["foo", "bar"].map(|x| x ++ "!")
            @"foo! bar!");
        insta::assert_snapshot!(
            env.render_ok("tag_each(words, empty)"),
            // -> words.map(|empty2| empty2 ++ ":" ++ empty)
            // The lambda parameter in `tag_each` is marked as `empty2` here.
            // The caller's 0-arg keyword comes through the alias parameter but
            // is not captured by the inner lambda.
            // -> ["foo", "bar"].map(|empty2| empty2 ++ ":" ++ true)
            @"foo:true bar:true");
        insta::assert_snapshot!(
            env.render_ok("with(10, |x| with(5, make_adder(x)))"),
            // -> with(10, |x| with(5, |x2| x2 + x))
            // The lambda parameter in `make_adder` is marked as `x2` here. The
            // caller variable comes through the alias parameter but is not
            // captured by the inner lambda.
            // -> with(5, |x2| x2 + 10)
            // -> 5 + 10
            @"15");
        insta::assert_snapshot!(
            env.render_ok("with(10, |x| apply_adder(x))"),
            // -> with(10, |x| with(5, make_adder(x)))
            // This is the same as above, with one more level of indirection.
            @"15");

        // Parallel binding in `with()` evaluates all value expressions in the
        // outer scope.
        insta::assert_snapshot!(
            env.render_ok("with(10, |x| with(1, x, |x, y| x + y))"),
            // -> with(1, 10, |x, y| x + y)
            // -> 1 + 10
            // -> 11
            @"11");

        // Static AST positions colliding with a lambda parameter and a global
        // alias.
        env.add_alias("pat", "'foo'");
        env.add_alias("id_lambda", "|y| y");
        // `pat` is shadowed and remains an identifier instead of expanding to
        // `'foo'`, so it is rejected where a static string pattern or string
        // literal is required.
        insta::assert_snapshot!(
            env.parse_err(r#"with("bar", |pat| "foobar".replace(pat, "X"))"#),
            @r#"
             --> 1:36
              |
            1 | with("bar", |pat| "foobar".replace(pat, "X"))
              |                                    ^-^
              |
              = Expected string pattern
            "#);
        insta::assert_snapshot!(
            env.parse_err(r#"with("bar", |pat| "foo".replace(exact:pat, "X"))"#),
            @r#"
             --> 1:39
              |
            1 | with("bar", |pat| "foo".replace(exact:pat, "X"))
              |                                       ^-^
              |
              = Expected string literal
            "#);
        // `id_lambda` is shadowed and remains an identifier instead of
        // expanding to `|y| y`, so is rejected at build time for not being a
        // lambda.
        insta::assert_snapshot!(
            env.parse_err("with(1, |id_lambda| words.map(id_lambda))"),
            @r#"
             --> 1:31
              |
            1 | with(1, |id_lambda| words.map(id_lambda))
              |                               ^-------^
              |
              = Expected lambda expression
            "#);

        // Unused function alias arguments skip type checking, but still expand
        // aliases.
        env.add_alias("ignore_arg(unused)", "'ok'");
        env.add_alias("rec_alias", "rec_alias");
        insta::assert_snapshot!(env.render_ok("ignore_arg(unknown_keyword)"), @"ok");
        insta::assert_snapshot!(env.parse_err("ignore_arg(rec_alias)"), @r#"
         --> 1:12
          |
        1 | ignore_arg(rec_alias)
          |            ^-------^
          |
          = In alias `rec_alias`
         --> 1:1
          |
        1 | rec_alias
          | ^-------^
          |
          = Alias `rec_alias` expanded recursively
        "#);

        // Separate namespaces: lambda parameters do not collide with function
        // aliases, pattern aliases, method names, or keyword argument names.
        env.add_alias("fn_ns(a)", "a ++ '!'");
        env.add_alias("pat_ns:a", "a ++ '?'");
        insta::assert_snapshot!(
            env.render_ok(r#"with("val", |fn_ns| fn_ns ++ " " ++ fn_ns("x"))"#),
            // -> with("val", |fn_ns| fn_ns ++ " " ++ "x" ++ '!')
            // -> "val" ++ " " ++ "x" ++ '!'
            @"val x!");
        insta::assert_snapshot!(
            env.render_ok(r#"with("val", |pat_ns| pat_ns ++ " " ++ pat_ns:"x")"#),
            // -> with("val", |pat_ns| pat_ns ++ " " ++ "x" ++ '?')
            // -> "val" ++ " " ++ "x" ++ '?'
            @"val x?");
        insta::assert_snapshot!(
            env.render_ok(r#"with("hi", |upper| upper.upper())"#),
            @"HI");
        insta::assert_snapshot!(
            env.render_ok(r#"with(true, |break_words| fill(3, "abcd", break_words=break_words))"#),
            @"
            abc
            d
            ");
        // Unlike keyword argument names, map keys and values are both evaluated
        // as expressions, so `sym` is resolved in both positions.
        insta::assert_snapshot!(
            env.render_ok(r#"with("k", |sym| json({sym => sym}))"#),
            @r#"{"k":"k"}"#);

        // Self-referential symbol aliases inside a lambda parameter of the same
        // name.
        env.add_alias("self_rec", "|self_rec| self_rec");
        env.add_alias(
            "indirect_rec_a",
            "words.map(|indirect_rec_a| indirect_rec_b)",
        );
        env.add_alias("indirect_rec_b", "indirect_rec_a");
        insta::assert_snapshot!(
            env.render_ok("words.map(self_rec)"),
            // -> words.map(|self_rec| self_rec)
            // `self_rec` shadows the global alias, so it becomes a valid lambda
            // and there is no recursion.
            @"foo bar");
        insta::assert_snapshot!(env.parse_err("indirect_rec_a"), @r#"
         --> 1:1
          |
        1 | indirect_rec_a
          | ^------------^
          |
          = In alias `indirect_rec_a`
         --> 1:28
          |
        1 | words.map(|indirect_rec_a| indirect_rec_b)
          |                            ^------------^
          |
          = In alias `indirect_rec_b`
         --> 1:1
          |
        1 | indirect_rec_a
          | ^------------^
          |
          = Alias `indirect_rec_a` expanded recursively
        "#);

        // Shadowing `self` with a lambda parameter affects `self` and
        // `self.method()` in the lambda body, while bare keywords and nested
        // aliases still use the global `self`.
        env.add_alias("use_self_empty", "self.empty()");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|self| self.upper() ++ ":" ++ empty)"#),
            @"A:true B:true C:true");
        insta::assert_snapshot!(env.render_ok("with(1, |self| use_self_empty)"), @"true");
        // Shadowing `self` with a global symbol alias does not affect bare
        // keywords.
        env.add_alias("self", "'self_alias'");
        insta::assert_snapshot!(env.render_ok(r#"self ++ ":" ++ empty"#), @"self_alias:true");
        insta::assert_snapshot!(
            env.render_ok(r#""a\nb\nc".lines().map(|self| self.upper() ++ ":" ++ empty)"#),
            // `empty` uses the global `self` context variable, so it evaluates
            // to `true`. `self` shadows the global variable, so `self.upper()`
            // is called on each line value.
            @"A:true B:true C:true");
    }
}
