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

//! Value types, conversion, and registration helpers for templates.

use std::any::Any;
use std::any::TypeId;
use std::assert_matches;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::rc::Rc;

use bstr::BString;

use crate::templater::BoxedSerialize;
use crate::templater::BoxedTemplate;
use crate::templater::Template;
use crate::templater::ValueTemplate;

/// Marker for opaque template value types.
pub trait OpaqueTemplateValue: Clone + 'static {}

/// Type that can be converted to/from the template runtime representation.
#[diagnostic::on_unimplemented(
    message = "`OpaqueTemplateValue` not implemented for the template value type `{Self}`"
)]
pub trait TemplateValue: Sized + 'static {
    /// Returns the descriptor for this type.
    fn value_type() -> TemplateValueType;

    /// Extracts a typed value.
    fn try_from_repr(repr: TemplateValueRepr) -> Result<Self, TemplateValueExtractionError>;

    /// Converts this value into its type-erased representation.
    fn into_repr(self) -> TemplateValueRepr;
}

/// Error extracting a typed value from its representation.
#[derive(Debug)]
pub enum TemplateValueExtractionError {
    UnexpectedType(TemplateValueType),
    MissingValue,
}

/// Describes template value types.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum TemplateValueType {
    Scalar(TypeId),
    Option(TypeId),
    List(Rc<TemplateValueTypeSpec>),
}

impl TemplateValueType {
    /// Whether this type is convertible to boolean.
    pub fn is_conditionable(&self) -> bool {
        match self {
            Self::Scalar(_) => {
                *self == BString::value_type()
                    || *self == String::value_type()
                    || *self == bool::value_type()
            }
            Self::Option(_) | Self::List(_) => true,
        }
    }
}

/// Describes concrete value types or abstract type capabilities.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum TemplateValueTypeSpec {
    Type(TemplateValueType),
    Any(AnyTemplateTypeOps),
}

impl TemplateValueTypeSpec {
    /// Whether this type is convertible to boolean.
    pub fn is_conditionable(&self) -> bool {
        match self {
            Self::Type(ty) => ty.is_conditionable(),
            Self::Any(_) => false,
        }
    }

    pub fn and(self, other: Self, registry: &TemplateTypeRegistry) -> Self {
        match (self, other) {
            // TODO: Allow T/Option<T> combination?
            // TODO: Allow List<T>/List<U> combination?
            (Self::Type(lty), Self::Type(rty)) if lty == rty => Self::Type(lty),
            (lspec, rspec) => {
                let lops = lspec.to_any_ops(registry);
                let rops = rspec.to_any_ops(registry);
                Self::Any(AnyTemplateTypeOps {
                    serialize: lops.serialize && rops.serialize,
                    template: lops.template && rops.template,
                })
            }
        }
    }

    pub fn to_any_ops(&self, registry: &TemplateTypeRegistry) -> AnyTemplateTypeOps {
        match self {
            Self::Type(ty) => AnyTemplateTypeOps::new(ty, registry),
            Self::Any(ops) => *ops,
        }
    }
}

/// Operations supported by the underlying value types.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AnyTemplateTypeOps {
    pub serialize: bool,
    pub template: bool,
}

impl AnyTemplateTypeOps {
    fn new(ty: &TemplateValueType, registry: &TemplateTypeRegistry) -> Self {
        match ty {
            TemplateValueType::Scalar(_) | TemplateValueType::Option(_) => Self {
                serialize: registry.get_to_serialize_fn(ty).is_some(),
                template: registry.get_to_template_fn(ty).is_some(),
            },
            TemplateValueType::List(item_ty_spec) => item_ty_spec.to_any_ops(registry),
        }
    }
}

/// Type-erased template runtime value.
///
/// For types supporting `Option<T>`, `T` and `Some(T)` share a representation
/// and can be extracted as either `T` or `Option<T>`. This allows optional
/// values to be implicitly unwrapped as `T`, including in comparisons.
///
/// The declared type still matters. `Option<T>` can be coerced to a boolean,
/// whereas `T` cannot.
#[derive(Clone, Debug)]
pub struct TemplateValueRepr {
    tagged: Tagged,
}

#[derive(Clone, Debug)]
enum Tagged {
    // Inline common value types:
    ByteString(BString),
    String(String),
    Boolean(bool),
    Integer(Option<i64>),
    Template(ValueTemplate),
    // Opaque value, or its type if no value is available:
    OpaqueSome(Rc<dyn Any>),
    OpaqueNone(TypeId),
    OpaqueList(Rc<dyn OpaqueTemplateValueList>),
    Labeled(Box<LabeledTemplateValue>),
    ValueList(Rc<TemplateValueList>),
}

impl TemplateValueRepr {
    /// Creates a value for an omitted expression of the given type.
    pub fn default_for(ty: &TemplateValueType) -> Self {
        let tagged = if *ty == BString::value_type() {
            Tagged::ByteString(Default::default())
        } else if *ty == String::value_type() {
            Tagged::String(Default::default())
        } else if *ty == bool::value_type() {
            Tagged::Boolean(Default::default())
        } else if *ty == i64::value_type() || *ty == <Option<i64>>::value_type() {
            Tagged::Integer(None)
        } else if *ty == ValueTemplate::value_type() {
            Tagged::Template(Rc::new("")) // or allow Option<Template> ?
        } else {
            match ty {
                TemplateValueType::Scalar(id) | TemplateValueType::Option(id) => {
                    Tagged::OpaqueNone(*id)
                }
                TemplateValueType::List(item_ty_spec) => {
                    Tagged::ValueList(Rc::new(TemplateValueList::empty(item_ty_spec.clone())))
                }
            }
        };
        Self { tagged }
    }

    /// Identifies the underlying value type.
    ///
    /// For types supporting `Option<T>`, this returns `Option(T)` instead of
    /// `Scalar(T)`.
    pub fn actual_value_type(&self) -> TemplateValueType {
        match &self.tagged {
            Tagged::ByteString(_) => BString::value_type(),
            Tagged::String(_) => String::value_type(),
            Tagged::Boolean(_) => bool::value_type(),
            Tagged::Integer(_) => <Option<i64>>::value_type(),
            Tagged::Template(_) => ValueTemplate::value_type(),
            Tagged::OpaqueSome(opaque) => TemplateValueType::Option(Rc::as_ref(opaque).type_id()),
            Tagged::OpaqueNone(id) => TemplateValueType::Option(*id),
            Tagged::OpaqueList(list) => list.value_type(),
            Tagged::Labeled(labeled) => labeled.repr.actual_value_type(),
            Tagged::ValueList(list) => list.value_type(),
        }
    }

    /// Whether the underlying value is `true` when evaluated to a condition.
    pub fn is_truthy(&self) -> bool {
        match &self.tagged {
            Tagged::ByteString(value) => !value.is_empty(),
            Tagged::String(value) => !value.is_empty(),
            Tagged::Boolean(value) => *value,
            Tagged::Integer(value) => value.is_some(),
            Tagged::Template(_) => true,
            Tagged::OpaqueSome(_) => true,
            Tagged::OpaqueNone(_) => false,
            Tagged::OpaqueList(list) => !list.is_empty(),
            Tagged::Labeled(labeled) => labeled.repr.is_truthy(),
            Tagged::ValueList(list) => !list.is_empty(),
        }
    }

    /// Attaches method-name labels to this value.
    ///
    /// A labeled value can still be extracted as the underlying value type.
    pub fn labeled(self, labels: Vec<String>) -> Self {
        let labeled = LabeledTemplateValue { repr: self, labels };
        let tagged = Tagged::Labeled(Box::new(labeled));
        Self { tagged }
    }

    /// Flattens nested labels recursively.
    pub fn flatten_labels(self) -> LabeledTemplateValue {
        let mut repr = self;
        let mut labels = Vec::new();
        while let Tagged::Labeled(labeled) = repr.tagged {
            repr = labeled.repr;
            labels.extend(labeled.labels);
        }
        LabeledTemplateValue { repr, labels }
    }

    fn strip_labels(self) -> Self {
        let mut repr = self;
        while let Tagged::Labeled(labeled) = repr.tagged {
            repr = labeled.repr;
        }
        repr
    }

    /// Extracts a native or dynamically typed list.
    pub fn try_into_opaque_list(
        self,
    ) -> Result<Rc<dyn OpaqueTemplateValueList>, TemplateValueExtractionError> {
        let repr = self.strip_labels();
        match repr.tagged {
            Tagged::OpaqueList(list) => Ok(list),
            Tagged::ValueList(list) => Ok(list),
            _ => Err(unexpected_type(&repr)),
        }
    }
}

/// Template runtime value with automatically-assigned method-name labels.
#[derive(Clone, Debug)]
pub struct LabeledTemplateValue {
    pub repr: TemplateValueRepr,
    pub labels: Vec<String>,
}

/// Abstraction for native and dynamically typed lists.
pub trait OpaqueTemplateValueList: Any {
    fn item_ty_spec(&self) -> Rc<TemplateValueTypeSpec>;
    fn is_empty(&self) -> bool;
    fn len(&self) -> usize;
    fn get_repr(&self, index: usize) -> Option<TemplateValueRepr>;
    fn into_repr_iter(self: Rc<Self>) -> Box<dyn Iterator<Item = TemplateValueRepr>>;
}

impl Debug for dyn OpaqueTemplateValueList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpaqueTemplateValueList")
            .finish_non_exhaustive()
    }
}

impl dyn OpaqueTemplateValueList {
    /// Returns the descriptor for this list type.
    fn value_type(&self) -> TemplateValueType {
        TemplateValueType::List(self.item_ty_spec())
    }
}

/// Dynamically typed list of template runtime values.
///
/// This wrapper type does not implement [`TemplateValue`] because no single
/// native type maps uniquely to or from it.
#[derive(Clone, Debug)]
pub struct TemplateValueList {
    /// Describes the items, including for empty lists. It's retained at runtime
    /// even when the list is stored as `Any`.
    pub item_ty_spec: Rc<TemplateValueTypeSpec>,
    pub items: Vec<TemplateValueRepr>,
}

impl TemplateValueList {
    /// Creates an empty list of the given item type.
    pub fn empty(item_ty_spec: Rc<TemplateValueTypeSpec>) -> Self {
        Self {
            item_ty_spec,
            items: vec![],
        }
    }

    /// Creates a new list with the given items.
    ///
    /// Each item must be compatible with this list's item type specification.
    pub fn with_items(&self, items: Vec<TemplateValueRepr>) -> Self {
        Self {
            item_ty_spec: self.item_ty_spec.clone(),
            items,
        }
    }

    /// Returns the descriptor for this list type.
    pub fn value_type(&self) -> TemplateValueType {
        TemplateValueType::List(self.item_ty_spec.clone())
    }

    /// Converts this list into its type-erased representation.
    pub fn into_repr(self) -> TemplateValueRepr {
        let tagged = Tagged::ValueList(Rc::new(self));
        TemplateValueRepr { tagged }
    }
}

impl OpaqueTemplateValueList for TemplateValueList {
    fn item_ty_spec(&self) -> Rc<TemplateValueTypeSpec> {
        self.item_ty_spec.clone()
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn get_repr(&self, index: usize) -> Option<TemplateValueRepr> {
        self.items.get(index).cloned()
    }

    fn into_repr_iter(self: Rc<Self>) -> Box<dyn Iterator<Item = TemplateValueRepr>> {
        let list = Rc::unwrap_or_clone(self);
        Box::new(list.items.into_iter())
    }
}

macro_rules! impl_inline_scalar_values {
    ($( $var:ident($ty:ty) ),* $(,)?) => {$(
        impl TemplateValue for $ty {
            fn value_type() -> TemplateValueType {
                TemplateValueType::Scalar(TypeId::of::<$ty>())
            }

            fn try_from_repr(
                repr: TemplateValueRepr,
            ) -> Result<Self, TemplateValueExtractionError> {
                let repr = repr.strip_labels();
                match repr.tagged {
                    Tagged::$var(value) => Ok(value),
                    _ => Err(unexpected_type(&repr)),
                }
            }

            fn into_repr(self) -> TemplateValueRepr {
                let tagged = Tagged::$var(self);
                TemplateValueRepr { tagged }
            }
        }
    )*};
}

macro_rules! impl_inline_optional_values {
    ($( $var:ident($ty:ty) ),* $(,)?) => {$(
        impl TemplateValue for $ty {
            fn value_type() -> TemplateValueType {
                TemplateValueType::Scalar(TypeId::of::<$ty>())
            }

            fn try_from_repr(
                repr: TemplateValueRepr,
            ) -> Result<Self, TemplateValueExtractionError> {
                <Option<$ty>>::try_from_repr(repr)?
                    .ok_or(TemplateValueExtractionError::MissingValue)
            }

            fn into_repr(self) -> TemplateValueRepr {
                let tagged = Tagged::$var(Some(self));
                TemplateValueRepr { tagged }
            }
        }

        impl TemplateValue for Option<$ty> {
            fn value_type() -> TemplateValueType {
                TemplateValueType::Option(TypeId::of::<$ty>())
            }

            fn try_from_repr(
                repr: TemplateValueRepr,
            ) -> Result<Self, TemplateValueExtractionError> {
                let repr = repr.strip_labels();
                match repr.tagged {
                    Tagged::$var(optional) => Ok(optional),
                    _ => Err(unexpected_type(&repr)),
                }
            }

            fn into_repr(self) -> TemplateValueRepr {
                let tagged = Tagged::$var(self);
                TemplateValueRepr { tagged }
            }
        }
    )*};
}

impl_inline_scalar_values! {
    ByteString(BString),
    String(String),
    Boolean(bool),
    Template(ValueTemplate),
}

impl_inline_optional_values! {
    Integer(i64),
}

impl<T: OpaqueTemplateValue> TemplateValue for T {
    fn value_type() -> TemplateValueType {
        TemplateValueType::Scalar(TypeId::of::<T>())
    }

    fn try_from_repr(repr: TemplateValueRepr) -> Result<Self, TemplateValueExtractionError> {
        <Option<T>>::try_from_repr(repr)?.ok_or(TemplateValueExtractionError::MissingValue)
    }

    fn into_repr(self) -> TemplateValueRepr {
        let tagged = Tagged::OpaqueSome(Rc::new(self));
        TemplateValueRepr { tagged }
    }
}

impl<T: OpaqueTemplateValue> TemplateValue for Option<T> {
    fn value_type() -> TemplateValueType {
        TemplateValueType::Option(TypeId::of::<T>())
    }

    fn try_from_repr(repr: TemplateValueRepr) -> Result<Self, TemplateValueExtractionError> {
        let repr = repr.strip_labels();
        match repr.tagged {
            Tagged::OpaqueSome(opaque) => {
                let value = downcast_value::<T>(opaque).map_err(|opaque| {
                    let tagged = Tagged::OpaqueSome(opaque);
                    unexpected_type(&TemplateValueRepr { tagged })
                })?;
                Ok(Some(value))
            }
            Tagged::OpaqueNone(id) if id == TypeId::of::<T>() => Ok(None),
            _ => Err(unexpected_type(&repr)),
        }
    }

    fn into_repr(self) -> TemplateValueRepr {
        let tagged = match self {
            Some(value) => Tagged::OpaqueSome(Rc::new(value)),
            None => Tagged::OpaqueNone(TypeId::of::<T>()),
        };
        TemplateValueRepr { tagged }
    }
}

macro_rules! impl_opaque_list_values {
    ($( <$($gen:ident : $bound:path),*> $item_ty:ty; )*) => {$(
        impl<$($gen: $bound),*> TemplateValue for Vec<$item_ty> {
            fn value_type() -> TemplateValueType {
                TemplateValueType::List(Rc::new(ty_spec_of::<$item_ty>()))
            }

            fn try_from_repr(
                repr: TemplateValueRepr,
            ) -> Result<Self, TemplateValueExtractionError> {
                let repr = repr.strip_labels();
                match repr.tagged {
                    Tagged::OpaqueList(opaque) => {
                        downcast_opaque_list::<Self>(opaque).map_err(|opaque| {
                            let tagged = Tagged::OpaqueList(opaque);
                            unexpected_type(&TemplateValueRepr { tagged })
                        })
                    }
                    Tagged::ValueList(list) if *list.item_ty_spec == ty_spec_of::<$item_ty>() => {
                        try_from_value_list(list)
                    }
                    _ => Err(unexpected_type(&repr)),
                }
            }

            fn into_repr(self) -> TemplateValueRepr {
                let tagged = Tagged::OpaqueList(Rc::new(self));
                TemplateValueRepr { tagged }
            }
        }
    )*};
}

impl_opaque_list_values! {
    <> BString;
    <> String;
    <T: OpaqueTemplateValue> T;
    <T: OpaqueTemplateValue> Option<T>;
}

impl<T: TemplateValue + Clone> OpaqueTemplateValueList for Vec<T> {
    fn item_ty_spec(&self) -> Rc<TemplateValueTypeSpec> {
        Rc::new(ty_spec_of::<T>())
    }

    fn is_empty(&self) -> bool {
        Self::is_empty(self)
    }

    fn len(&self) -> usize {
        Self::len(self)
    }

    fn get_repr(&self, index: usize) -> Option<TemplateValueRepr> {
        self.get(index).cloned().map(T::into_repr)
    }

    fn into_repr_iter(self: Rc<Self>) -> Box<dyn Iterator<Item = TemplateValueRepr>> {
        let list = Rc::unwrap_or_clone(self);
        Box::new(list.into_iter().map(T::into_repr))
    }
}

fn downcast_value<T: Clone + 'static>(opaque: Rc<dyn Any>) -> Result<T, Rc<dyn Any>> {
    let value = Rc::downcast(opaque)?;
    Ok(Rc::unwrap_or_clone(value))
}

fn downcast_opaque_list<T: Clone + 'static>(
    opaque: Rc<dyn OpaqueTemplateValueList>,
) -> Result<T, Rc<dyn OpaqueTemplateValueList>> {
    if (Rc::as_ref(&opaque) as &dyn Any).is::<T>() {
        let value = Rc::downcast(opaque).unwrap();
        Ok(Rc::unwrap_or_clone(value))
    } else {
        Err(opaque)
    }
}

fn try_from_value_list<T: TemplateValue>(
    list: Rc<TemplateValueList>,
) -> Result<Vec<T>, TemplateValueExtractionError> {
    let list = Rc::unwrap_or_clone(list);
    list.items.into_iter().map(T::try_from_repr).collect()
}

fn missing_to_none<T>(
    result: Result<T, TemplateValueExtractionError>,
) -> Result<Option<T>, TemplateValueExtractionError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err @ TemplateValueExtractionError::UnexpectedType(_)) => Err(err),
        Err(TemplateValueExtractionError::MissingValue) => Ok(None),
    }
}

fn ty_spec_of<T: TemplateValue>() -> TemplateValueTypeSpec {
    TemplateValueTypeSpec::Type(T::value_type())
}

fn unexpected_type(repr: &TemplateValueRepr) -> TemplateValueExtractionError {
    TemplateValueExtractionError::UnexpectedType(repr.actual_value_type())
}

type CastFn<T> = fn(TemplateValueRepr) -> Result<T, TemplateValueExtractionError>;
type BinaryFn<T> =
    fn(TemplateValueRepr, TemplateValueRepr) -> Result<T, TemplateValueExtractionError>;
type TransformFn = CastFn<TemplateValueRepr>;
type ToTemplateFn = CastFn<BoxedTemplate>;
type ToSerializeFn = CastFn<BoxedSerialize>;
type EqFn = BinaryFn<bool>;
type CmpFn = BinaryFn<Option<Ordering>>;

pub struct TemplateTypeRegistry {
    type_names: HashMap<TemplateValueType, &'static str>,
    newtypes: HashMap<TemplateValueType, (TemplateValueType, TransformFn)>,
    to_template_fns: HashMap<TemplateValueType, ToTemplateFn>,
    separators: HashMap<TemplateValueType, &'static str>,
    to_serialize_fns: HashMap<TemplateValueType, ToSerializeFn>,
    eq_fns: HashMap<TemplateValueType, HashMap<TemplateValueType, EqFn>>,
    cmp_fns: HashMap<TemplateValueType, HashMap<TemplateValueType, CmpFn>>,
}

impl TemplateTypeRegistry {
    pub fn empty() -> Self {
        Self {
            type_names: HashMap::new(),
            newtypes: HashMap::new(),
            to_template_fns: HashMap::new(),
            separators: HashMap::new(),
            to_serialize_fns: HashMap::new(),
            eq_fns: HashMap::new(),
            cmp_fns: HashMap::new(),
        }
    }

    /// Registers a new template value type with its `Option` type.
    #[track_caller]
    pub fn register<T>(
        &mut self,
        type_name: &'static str,
    ) -> TemplateTypeRegistration<'_, T, Option<T>>
    where
        T: TemplateValue,
        Option<T>: TemplateValue,
    {
        assert_matches!(T::value_type(), TemplateValueType::Scalar(_));
        let old_type_name = self.type_names.insert(T::value_type(), type_name);
        assert_eq!(old_type_name, None, "type already registered: {type_name}");
        TemplateTypeRegistration {
            registry: self,
            ty: PhantomData,
        }
    }

    /// Registers a new template value type.
    ///
    /// For types supporting `Option<T>`, use `register()`.
    #[track_caller]
    pub(crate) fn register_scalar<T: TemplateValue>(
        &mut self,
        type_name: &'static str,
    ) -> TemplateTypeRegistration<'_, T, T> {
        assert_matches!(T::value_type(), TemplateValueType::Scalar(_));
        let old_type_name = self.type_names.insert(T::value_type(), type_name);
        assert_eq!(old_type_name, None, "type already registered: {type_name}");
        TemplateTypeRegistration {
            registry: self,
            ty: PhantomData,
        }
    }

    fn insert_newtype_of<T: TemplateValue + Into<U>, U: TemplateValue>(&mut self) {
        self.newtypes.insert(
            T::value_type(),
            (U::value_type(), try_newtype_into_inner::<T, U>),
        );
    }

    fn insert_formattable<T: TemplateValue + Template>(&mut self) {
        self.to_template_fns
            .insert(T::value_type(), try_into_template::<T>);
    }

    fn insert_separator<T: TemplateValue>(&mut self, sep: &'static str) {
        self.separators.insert(T::value_type(), sep);
    }

    fn insert_serializable<T: TemplateValue + serde::Serialize>(&mut self) {
        self.to_serialize_fns
            .insert(T::value_type(), try_into_serialize::<T>);
    }

    fn insert_equatable_with<T: TemplateValue + PartialEq<U>, U: TemplateValue>(&mut self) {
        self.eq_fns
            .entry(T::value_type())
            .or_default()
            .insert(U::value_type(), try_eq::<T, U>);
    }

    fn insert_comparable_with<T: TemplateValue + PartialOrd<U>, U: TemplateValue>(&mut self) {
        self.cmp_fns
            .entry(T::value_type())
            .or_default()
            .insert(U::value_type(), try_cmp::<T, U>);
    }

    pub fn get_type_name(&self, ty: &TemplateValueType) -> Option<&'static str> {
        self.type_names.get(ty).copied()
    }

    pub fn get_newtype(&self, ty: &TemplateValueType) -> Option<(&TemplateValueType, TransformFn)> {
        self.newtypes.get(ty).map(|(ty, f)| (ty, *f))
    }

    pub fn get_to_template_fn(&self, ty: &TemplateValueType) -> Option<ToTemplateFn> {
        self.to_template_fns.get(ty).copied()
    }

    pub fn get_separator(&self, ty: &TemplateValueType) -> Option<&'static str> {
        self.separators.get(ty).copied()
    }

    pub fn get_to_serialize_fn(&self, ty: &TemplateValueType) -> Option<ToSerializeFn> {
        self.to_serialize_fns.get(ty).copied()
    }

    pub fn get_eq_fn(&self, ty1: &TemplateValueType, ty2: &TemplateValueType) -> Option<EqFn> {
        self.eq_fns.get(ty1)?.get(ty2).copied()
    }

    pub fn get_cmp_fn(&self, ty1: &TemplateValueType, ty2: &TemplateValueType) -> Option<CmpFn> {
        self.cmp_fns.get(ty1)?.get(ty2).copied()
    }
}

pub struct TemplateTypeRegistration<'a, T, OptT> {
    registry: &'a mut TemplateTypeRegistry,
    ty: PhantomData<fn(T, OptT)>,
}

impl<T, OptT> TemplateTypeRegistration<'_, T, OptT>
where
    T: TemplateValue,
    OptT: TemplateValue,
{
    // While TypeId::of() is const fn, PartialEq isn't yet.
    fn has_option_type(&self) -> bool {
        TypeId::of::<T>() != TypeId::of::<OptT>()
    }

    /// Registers this type as a newtype of `U`.
    ///
    /// A newtype value can be coerced to its underlying type when the expected
    /// type is known. If this type lacks a method table, `U`'s method table is
    /// used instead. Other conversions and comparison functions do not trigger
    /// this coercion and must be implemented for the newtype as needed.
    #[track_caller]
    pub fn newtype_of<U>(self) -> Self
    where
        T: Into<U>,
        U: TemplateValue,
    {
        assert_matches!(U::value_type(), TemplateValueType::Scalar(_));
        self.registry.insert_newtype_of::<T, U>();
        self
    }

    /// Registers this as a formattable type.
    pub fn formattable(self) -> Self
    where
        T: Template,
        OptT: Template,
    {
        self.registry.insert_formattable::<T>();
        if self.has_option_type() {
            self.registry.insert_formattable::<OptT>();
        }
        self
    }

    /// Registers list separator for this type.
    pub fn separated_with(self, sep: &'static str) -> Self
    where
        // matters only for formattable types
        T: Template,
        OptT: Template,
    {
        self.registry.insert_separator::<T>(sep);
        if self.has_option_type() {
            self.registry.insert_separator::<OptT>(sep);
        }
        self
    }

    /// Registers this as a serializable type.
    pub fn serializable(self) -> Self
    where
        T: serde::Serialize,
        OptT: serde::Serialize,
    {
        self.registry.insert_serializable::<T>();
        if self.has_option_type() {
            self.registry.insert_serializable::<OptT>();
        }
        self
    }

    /// Registers native serialization support for `List`.
    ///
    /// This is needed only for optimization; lists can still be serialized
    /// through dynamic paths.
    pub fn list_serializable(self) -> Self
    where
        T: serde::Serialize,
        OptT: serde::Serialize,
        Vec<T>: TemplateValue,
        Vec<OptT>: TemplateValue,
    {
        self.registry.insert_serializable::<Vec<T>>();
        if self.has_option_type() {
            self.registry.insert_serializable::<Vec<OptT>>();
        }
        self
    }

    /// Registers this as an equality-comparable type.
    pub fn equatable(self) -> Self
    where
        T: Eq,
    {
        self.registry.insert_equatable_with::<T, T>();
        self
    }

    /// Registers this and other as equality-comparable types.
    ///
    /// The comparison function is registered for both `self == other` and
    /// `other == self`, allowing core types to be compared with non-core types.
    #[track_caller]
    pub fn equatable_with<U>(self) -> Self
    where
        T: PartialEq<U>,
        U: PartialEq<T> + TemplateValue,
    {
        assert_matches!(U::value_type(), TemplateValueType::Scalar(_));
        self.registry.insert_equatable_with::<T, U>();
        self.registry.insert_equatable_with::<U, T>();
        self
    }

    /// Registers this as an order-comparable type.
    pub fn comparable(self) -> Self
    where
        T: Ord,
    {
        self.registry.insert_comparable_with::<T, T>();
        self
    }

    /// Registers this and other as order-comparable types.
    ///
    /// The comparison function is registered for both `self <=> other` and
    /// `other <=> self`, allowing core types to be compared with non-core
    /// types.
    #[track_caller]
    pub fn comparable_with<U>(self) -> Self
    where
        T: PartialOrd<U>,
        U: PartialOrd<T> + TemplateValue,
    {
        assert_matches!(U::value_type(), TemplateValueType::Scalar(_));
        self.registry.insert_comparable_with::<T, U>();
        self.registry.insert_comparable_with::<U, T>();
        self
    }
}

fn try_newtype_into_inner<T: TemplateValue + Into<U>, U: TemplateValue>(
    repr: TemplateValueRepr,
) -> Result<TemplateValueRepr, TemplateValueExtractionError> {
    let value = T::try_from_repr(repr)?;
    Ok(Into::<U>::into(value).into_repr())
}

fn try_into_template<T: TemplateValue + Template>(
    repr: TemplateValueRepr,
) -> Result<BoxedTemplate, TemplateValueExtractionError> {
    let value = T::try_from_repr(repr)?;
    Ok(Box::new(value))
}

fn try_into_serialize<T: TemplateValue + serde::Serialize>(
    repr: TemplateValueRepr,
) -> Result<BoxedSerialize, TemplateValueExtractionError> {
    let value = T::try_from_repr(repr)?;
    Ok(Box::new(value))
}

fn try_eq<T: TemplateValue + PartialEq<U>, U: TemplateValue>(
    repr1: TemplateValueRepr,
    repr2: TemplateValueRepr,
) -> Result<bool, TemplateValueExtractionError> {
    // Comparison between T and Option<U> doesn't fail, and returns false if
    // only one side is None. This is more capable than comparing Option<T> and
    // Option<U> because PartialEq isn't implemented for different types wrapped
    // in Option.
    let value1 = missing_to_none(T::try_from_repr(repr1))?;
    let value2 = missing_to_none(U::try_from_repr(repr2))?;
    match (value1, value2) {
        (Some(v1), Some(v2)) => Ok(v1 == v2),
        (Some(_), None) | (None, Some(_)) => Ok(false),
        (None, None) => Ok(true),
    }
}

fn try_cmp<T: TemplateValue + PartialOrd<U>, U: TemplateValue>(
    repr1: TemplateValueRepr,
    repr2: TemplateValueRepr,
) -> Result<Option<Ordering>, TemplateValueExtractionError> {
    let value1 = missing_to_none(T::try_from_repr(repr1))?;
    let value2 = missing_to_none(U::try_from_repr(repr2))?;
    match (value1, value2) {
        (Some(v1), Some(v2)) => Ok(v1.partial_cmp(&v2)),
        (Some(_), None) | (None, Some(_)) => Ok(None),
        (None, None) => Ok(Some(Ordering::Equal)),
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Value(i32);
    #[derive(Clone, Debug)]
    struct Other;

    impl OpaqueTemplateValue for Value {}
    impl OpaqueTemplateValue for Other {}

    #[test]
    fn test_opaque_values() {
        let scalar_value = Value(42).into_repr();
        assert_matches!(Value::try_from_repr(scalar_value.clone()), Ok(Value(42)));
        assert_matches!(
            Option::<Value>::try_from_repr(scalar_value.clone()),
            Ok(Some(Value(42)))
        );

        let none_value = None::<Value>.into_repr();
        assert_matches!(
            Value::try_from_repr(none_value.clone()),
            Err(TemplateValueExtractionError::MissingValue)
        );
        assert_matches!(Option::<Value>::try_from_repr(none_value.clone()), Ok(None));

        let some_value = Some(Value(42)).into_repr();
        assert_matches!(Value::try_from_repr(some_value.clone()), Ok(Value(42)));
        assert_matches!(
            Option::<Value>::try_from_repr(some_value.clone()),
            Ok(Some(Value(42)))
        );

        let some_other = Some(Other).into_repr();
        assert_matches!(
            Value::try_from_repr(some_other.clone()),
            Err(TemplateValueExtractionError::UnexpectedType(ty))
                if ty == <Option<Other>>::value_type()
        );
        assert_matches!(
            Option::<Value>::try_from_repr(some_other.clone()),
            Err(TemplateValueExtractionError::UnexpectedType(ty))
                if ty == <Option<Other>>::value_type()
        );

        let none_other = None::<Other>.into_repr();
        assert_matches!(
            Value::try_from_repr(none_other.clone()),
            Err(TemplateValueExtractionError::UnexpectedType(ty))
                if ty == <Option<Other>>::value_type()
        );
        assert_matches!(
            Option::<Value>::try_from_repr(none_other.clone()),
            Err(TemplateValueExtractionError::UnexpectedType(ty))
                if ty == <Option<Other>>::value_type()
        );
    }

    #[test]
    fn test_labeled_values() {
        let inline_value = true
            .into_repr()
            .labeled(vec!["foo".to_owned()])
            .labeled(vec!["bar".to_owned(), "baz".to_owned()]);
        assert_eq!(inline_value.actual_value_type(), bool::value_type());
        assert_matches!(bool::try_from_repr(inline_value.clone()), Ok(true));
        assert_matches!(
            inline_value.clone().flatten_labels().repr.tagged,
            Tagged::Boolean(true)
        );
        assert_eq!(
            inline_value.clone().flatten_labels().labels,
            vec!["bar".to_owned(), "baz".to_owned(), "foo".to_owned()]
        );

        let optional_value = Some(42_i64).into_repr().labeled(vec!["foo".to_owned()]);
        assert_matches!(i64::try_from_repr(optional_value.clone()), Ok(42));
        assert_matches!(
            <Option<i64>>::try_from_repr(optional_value.clone()),
            Ok(Some(42))
        );

        let opaque_value = Value(42).into_repr().labeled(vec!["foo".to_owned()]);
        assert_matches!(Value::try_from_repr(opaque_value.clone()), Ok(Value(42)));
        assert_matches!(
            <Option<Value>>::try_from_repr(opaque_value.clone()),
            Ok(Some(Value(42)))
        );

        let list_value = vec!["content".to_owned()]
            .into_repr()
            .labeled(vec!["foo".to_owned()]);
        assert_matches!(
            <Vec<String>>::try_from_repr(list_value.clone()),
            Ok(v) if v == vec!["content".to_owned()]
        );
    }

    #[test]
    fn test_labeled_value_list() {
        let inline_value = true.into_repr().labeled(vec!["foo".to_owned()]);

        let item_ty_spec = Rc::new(TemplateValueTypeSpec::Type(bool::value_type()));
        let list_value = TemplateValueList::empty(item_ty_spec.clone())
            .with_items(vec![inline_value.clone()])
            .into_repr()
            .labeled(vec!["foo".to_owned()]);
        assert_eq!(
            list_value.actual_value_type(),
            TemplateValueType::List(item_ty_spec.clone())
        );
        assert_matches!(
            list_value.clone().try_into_opaque_list(),
            Ok(list) if list.item_ty_spec() == item_ty_spec && list.len() == 1
        );
    }

    #[test]
    fn test_value_list_to_opaque() {
        let value = Value(42).into_repr().labeled(vec!["foo".to_owned()]);

        let item_ty_spec = Rc::new(TemplateValueTypeSpec::Type(Value::value_type()));
        let list_value = TemplateValueList::empty(item_ty_spec.clone())
            .with_items(vec![value.clone()])
            .into_repr()
            .labeled(vec!["foo".to_owned()]);

        assert_matches!(
            <Vec<Value>>::try_from_repr(list_value.clone()),
            Ok(list) if list == vec![Value(42)]
        );
        assert_matches!(
            <Vec<Other>>::try_from_repr(list_value.clone()),
            Err(TemplateValueExtractionError::UnexpectedType(ty))
                if ty == <Vec<Value>>::value_type()
        );
    }
}
