// Copyright 2023 The Jujutsu Authors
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

//! Generic data structures and algorithms for working with merges and diffs of
//! values.

use std::collections::HashMap;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::hash::Hash;
use std::iter;
use std::iter::zip;
use std::ops::Deref;
use std::slice;

use futures::future::try_join_all;
use itertools::Itertools as _;
use smallvec::SmallVec;
use smallvec::smallvec;
use smallvec::smallvec_inline;

use crate::content_hash::ContentHash;
use crate::content_hash::DigestUpdate;

/// A generic diff/transition from one value to another.
///
/// This is not a diff in the `patch(1)` sense. See `diff::ContentDiff` for
/// that.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Diff<T> {
    /// The state before
    pub before: T,
    /// The state after
    pub after: T,
}

impl<T> Diff<T> {
    /// Create a new diff
    pub fn new(before: T, after: T) -> Self {
        Self { before, after }
    }

    /// Apply a function to both values
    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Diff<U> {
        Diff {
            before: f(self.before),
            after: f(self.after),
        }
    }

    /// Combine a `Diff<T>` and a `Diff<U>` into a `Diff<(T, U)>`.
    pub fn zip<U>(self, other: Diff<U>) -> Diff<(T, U)> {
        Diff {
            before: (self.before, other.before),
            after: (self.after, other.after),
        }
    }

    /// Inverts a diff, swapping the before and after terms.
    pub fn invert(self) -> Self {
        Self {
            before: self.after,
            after: self.before,
        }
    }

    /// Convert a `&Diff<T>` into a `Diff<&T>`.
    pub fn as_ref(&self) -> Diff<&T> {
        Diff {
            before: &self.before,
            after: &self.after,
        }
    }

    /// Converts a `Diff<T>` or `&Diff<T>` to `Diff<&T::Target>`. (e.g.
    /// `Diff<String>` to `Diff<&str>`)
    pub fn as_deref(&self) -> Diff<&T::Target>
    where
        T: Deref,
    {
        self.as_ref().map(Deref::deref)
    }

    /// Convert a diff into an array `[before, after]`.
    pub fn into_array(self) -> [T; 2] {
        [self.before, self.after]
    }
}

impl<T: Eq> Diff<T> {
    /// Whether the diff represents a change, i.e. if `before` and `after` are
    /// not equal
    pub fn is_changed(&self) -> bool {
        self.before != self.after
    }
}

/// Whether to resolve conflict that makes the same change at all sides.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SameChange {
    /// Leaves same-change conflict unresolved.
    Keep,
    /// Resolves same-change conflict as if one side were unchanged.
    /// (i.e. `A+(A-B)=A`)
    ///
    /// This matches what Git and Mercurial do (in the 3-way case at least), but
    /// not what Darcs does. It means that repeated 3-way merging of multiple
    /// trees may give different results depending on the order of merging.
    Accept,
}

/// Attempt to resolve trivial conflicts between the inputs. There must be
/// an odd number of terms.
pub fn trivial_merge<T>(values: &[T], same_change: SameChange) -> Option<&T>
where
    T: Eq + Hash,
{
    assert!(
        values.len() % 2 == 1,
        "trivial_merge() requires an odd number of terms"
    );
    // Optimize the common cases of 3-way merge and 1-way (non-)merge
    if let [add] = values {
        return Some(add);
    } else if let [add0, remove, add1] = values {
        return if add0 == add1 && same_change == SameChange::Accept {
            Some(add0)
        } else if add0 == remove {
            Some(add1)
        } else if add1 == remove {
            Some(add0)
        } else {
            None
        };
    }

    // Number of occurrences of each value, with positive indexes counted as +1 and
    // negative as -1, thereby letting positive and negative terms with the same
    // value (i.e. key in the map) cancel each other.
    let mut counts: HashMap<&T, i32> = HashMap::new();
    for (value, n) in zip(values, [1, -1].into_iter().cycle()) {
        counts.entry(value).and_modify(|e| *e += n).or_insert(n);
    }

    // Collect non-zero value. Values with a count of 0 means that they have
    // canceled out.
    counts.retain(|_, count| *count != 0);
    if counts.len() == 1 {
        // If there is a single value with a count of 1 left, then that is the result.
        let (value, count) = counts.into_iter().next().unwrap();
        assert_eq!(count, 1);
        Some(value)
    } else if counts.len() == 2 && same_change == SameChange::Accept {
        // All sides made the same change.
        let [(value1, count1), (value2, count2)] = counts.into_iter().next_array().unwrap();
        assert_eq!(count1 + count2, 1);
        if count1 > 0 {
            Some(value1)
        } else {
            Some(value2)
        }
    } else {
        None
    }
}

/// A generic representation of merged values.
///
/// There is exactly one more `adds()` than `removes()`. When interpreted as a
/// series of diffs, the merge's (i+1)-st add is matched with the i-th
/// remove. The zeroth add is considered a diff from the non-existent state.
#[derive(PartialEq, Eq, Hash, Clone, serde::Serialize)]
#[serde(transparent)]
pub struct Merge<T> {
    /// Alternates between positive and negative terms, starting with positive.
    values: SmallVec<[T; 1]>,
}

impl<T: ContentHash> ContentHash for Merge<T> {
    fn hash(&self, state: &mut impl DigestUpdate) {
        self.as_slice().hash(state);
    }
}

impl<T: Debug> Debug for Merge<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        // Format like an enum with two variants to make it less verbose in the common
        // case of a resolved state.
        if let Some(value) = self.as_resolved() {
            f.debug_tuple("Resolved").field(value).finish()
        } else {
            f.debug_tuple("Conflicted").field(&self.values).finish()
        }
    }
}

impl<T> Merge<T> {
    /// Creates a `Merge` from the given values, in which positive and negative
    /// terms alternate.
    pub fn from_vec(values: impl Into<SmallVec<[T; 1]>>) -> Self {
        let values = values.into();
        assert!(values.len() % 2 != 0, "must have an odd number of terms");
        Self { values }
    }

    /// Creates a new merge object from the given removes and adds.
    pub fn from_removes_adds(
        removes: impl IntoIterator<Item = T>,
        adds: impl IntoIterator<Item = T>,
    ) -> Self {
        let removes = removes.into_iter();
        let mut adds = adds.into_iter();
        let mut values = SmallVec::with_capacity(removes.size_hint().0 * 2 + 1);
        values.push(adds.next().expect("must have at least one add"));
        for diff in removes.zip_longest(adds) {
            let (remove, add) = diff.both().expect("must have one more adds than removes");
            values.extend([remove, add]);
        }
        Self { values }
    }

    /// Creates a `Merge` from a first side and a series of diffs to apply to
    /// that side.
    pub fn from_diffs(first_side: T, diffs: impl IntoIterator<Item = Diff<T>>) -> Self {
        let values = iter::once(first_side)
            .chain(diffs.into_iter().flat_map(Diff::into_array))
            .collect();
        Self { values }
    }

    /// Creates a `Merge` with a single resolved value.
    pub const fn resolved(value: T) -> Self {
        Self {
            values: smallvec_inline![value],
        }
    }

    /// Creates a `Merge` by repeating a single value.
    pub fn repeated(value: T, num_sides: usize) -> Self
    where
        T: Clone,
    {
        Self {
            values: smallvec![value; num_sides * 2 - 1],
        }
    }

    /// The removed values, also called negative terms.
    pub fn removes(&self) -> impl ExactSizeIterator<Item = &T> {
        self.values[1..].iter().step_by(2)
    }

    /// The added values, also called positive terms.
    pub fn adds(&self) -> impl ExactSizeIterator<Item = &T> {
        self.values.iter().step_by(2)
    }

    /// Return the removed values and added values and take the ownership.
    pub fn into_removes_adds(
        self,
    ) -> (
        impl ExactSizeIterator<Item = T>,
        impl ExactSizeIterator<Item = T>,
    ) {
        let (removes, adds): (Vec<_>, Vec<_>) = self
            .values
            .into_iter()
            .enumerate()
            .partition(|(n, _)| *n % 2 == 1);
        (
            removes.into_iter().map(|(_, item)| item),
            adds.into_iter().map(|(_, item)| item),
        )
    }

    /// Returns the zeroth added value, which is guaranteed to exist.
    pub fn first(&self) -> &T {
        &self.values[0]
    }

    /// Returns the `index`-th removed value, which is considered belonging to
    /// the `index`-th diff pair.
    pub fn get_remove(&self, index: usize) -> Option<&T> {
        self.values.get(index * 2 + 1)
    }

    /// Returns the `index`-th added value, which is considered belonging to the
    /// `index-1`-th diff pair. The zeroth add is a diff from the non-existent
    /// state.
    pub fn get_add(&self, index: usize) -> Option<&T> {
        self.values.get(index * 2)
    }

    /// Removes the specified "removed"/"added" values. The removed slots are
    /// replaced by the last "removed"/"added" values.
    pub fn swap_remove(&mut self, remove_index: usize, add_index: usize) -> (T, T) {
        // Swap with the last "added" and "removed" values in order.
        let add = self.values.swap_remove(add_index * 2);
        let remove = self.values.swap_remove(remove_index * 2 + 1);
        (remove, add)
    }

    /// The number of positive terms in the conflict.
    pub fn num_sides(&self) -> usize {
        self.values.len() / 2 + 1
    }

    /// Whether this merge is resolved. Does not resolve trivial merges.
    pub fn is_resolved(&self) -> bool {
        self.values.len() == 1
    }

    /// Returns the resolved value, if this merge is resolved. Does not
    /// resolve trivial merges.
    pub fn as_resolved(&self) -> Option<&T> {
        if let [value] = &self.values[..] {
            Some(value)
        } else {
            None
        }
    }

    /// Returns the resolved value, if this merge is resolved. Otherwise returns
    /// the merge itself as an `Err`. Does not resolve trivial merges.
    pub fn into_resolved(mut self) -> Result<T, Self> {
        if self.values.len() == 1 {
            Ok(self.values.pop().unwrap())
        } else {
            Err(self)
        }
    }

    /// Apply a `SimplificationMapping` to the merge.
    #[must_use]
    pub fn simplify_with_mapping(&self, mapping: &SimplificationMapping) -> Self
    where
        T: Clone,
    {
        // Reorder values based on their new indices in the simplified merge.
        let values = mapping
            .new_to_old_indices
            .iter()
            .map(|index| self.values[*index].clone())
            .collect();
        Self { values }
    }

    /// Replaces each term that cancels out against an equal term of the
    /// opposite sign (i.e. each term [`Self::simplify()`] would drop) by
    /// `replacement`. The result is equivalent to the input and has the same
    /// arity.
    #[must_use]
    pub fn replace_canceled_terms(mut self, replacement: T) -> Self
    where
        T: PartialEq + Clone,
    {
        // Avoid allocating the mapping in the common case
        if self.is_resolved() {
            return self;
        }
        let mapping = SimplificationMapping::for_merge(&self);
        let mut kept_indices = mapping.new_to_old_indices;
        kept_indices.sort_unstable();
        let mut kept_indices = kept_indices.into_iter().peekable();
        for (index, value) in self.values.iter_mut().enumerate() {
            if kept_indices.next_if_eq(&index).is_none() {
                *value = replacement.clone();
            }
        }
        self
    }

    /// Simplify the merge by joining diffs like A->B and B->C into A->C.
    /// Also drops trivial diffs like A->A.
    #[must_use]
    pub fn simplify(&self) -> Self
    where
        T: PartialEq + Clone,
    {
        let mapping = SimplificationMapping::for_merge(self);
        self.simplify_with_mapping(&mapping)
    }

    /// Updates the merge based on the given simplified merge using the provided
    /// `SimplificationMapping`.
    pub fn update_from_simplified(
        mut self,
        simplified: Self,
        mapping: &SimplificationMapping,
    ) -> Self {
        assert_eq!(mapping.old_num_sides(), self.num_sides());
        assert_eq!(mapping.new_num_sides(), simplified.num_sides());
        for (&index, value) in mapping.new_to_old_indices.iter().zip(simplified.values) {
            self.values[index] = value;
        }
        self
    }

    /// If this merge can be trivially resolved, returns the value it resolves
    /// to.
    pub fn resolve_trivial(&self, same_change: SameChange) -> Option<&T>
    where
        T: Eq + Hash,
    {
        trivial_merge(&self.values, same_change)
    }

    /// Returns a slice containing the terms. The items will alternate between
    /// positive and negative terms, starting with positive (since there's one
    /// more of those).
    pub fn as_slice(&self) -> &[T] {
        &self.values
    }

    /// Returns an iterator over references to the terms. The items will
    /// alternate between positive and negative terms, starting with
    /// positive (since there's one more of those).
    pub fn iter(&self) -> slice::Iter<'_, T> {
        self.values.iter()
    }

    /// A version of `Merge::iter()` that iterates over mutable references.
    pub fn iter_mut(&mut self) -> slice::IterMut<'_, T> {
        self.values.iter_mut()
    }

    /// Creates a new merge by applying `f` to each remove and add.
    pub fn map<'a, U>(&'a self, f: impl FnMut(&'a T) -> U) -> Merge<U> {
        let values = self.values.iter().map(f).collect();
        Merge { values }
    }

    /// Creates a new merge by applying `f` to each remove and add, consuming
    /// `self`.
    pub fn into_map<U>(self, f: impl FnMut(T) -> U) -> Merge<U> {
        let values = self.values.into_iter().map(f).collect();
        Merge { values }
    }

    /// Creates a new merge by applying `f` to each remove and add, returning
    /// `Err` if `f` returns `Err` for any of them.
    pub fn try_map<'a, U, E>(
        &'a self,
        f: impl FnMut(&'a T) -> Result<U, E>,
    ) -> Result<Merge<U>, E> {
        let values = self.values.iter().map(f).try_collect()?;
        Ok(Merge { values })
    }

    /// Creates a new merge by applying the async function `f` to each remove
    /// and add, running them concurrently, and returning `Err` if `f`
    /// returns `Err` for any of them.
    pub async fn try_map_async<'a, F, U, E>(
        &'a self,
        f: impl FnMut(&'a T) -> F,
    ) -> Result<Merge<U>, E>
    where
        F: Future<Output = Result<U, E>>,
    {
        let values = try_join_all(self.values.iter().map(f)).await?;
        Ok(Merge {
            values: values.into(),
        })
    }

    /// Converts a `&Merge<T>` into a `Merge<&T>`.
    pub fn as_ref(&self) -> Merge<&T> {
        let values = self.values.iter().collect();
        Merge { values }
    }

    /// Zip two merges which have the same number of terms. Panics if the merges
    /// don't have the same number of terms.
    pub fn zip<U>(self, other: Merge<U>) -> Merge<(T, U)> {
        assert_eq!(self.values.len(), other.values.len());
        let values = self.values.into_iter().zip(other.values).collect();
        Merge { values }
    }
}

impl<T, U> Merge<(T, U)> {
    /// Unzips a merge of pairs into a pair of merges.
    pub fn unzip(self) -> (Merge<T>, Merge<U>) {
        let (left, right) = self.values.into_iter().unzip();
        (Merge { values: left }, Merge { values: right })
    }
}

/// A mapping that can be used to simplify or permute a `Merge<T>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimplificationMapping {
    new_to_old_indices: Vec<usize>,
    old_len: usize,
}

impl SimplificationMapping {
    /// Returns a `SimplificationMapping` that would simplify the given merge.
    pub fn for_merge<T>(merge: &Merge<T>) -> Self
    where
        T: PartialEq,
    {
        let unsimplified_len = merge.values.len();
        let mut simplified_to_original_indices = (0..unsimplified_len).collect_vec();

        let mut add_index = 0;
        while add_index < simplified_to_original_indices.len() {
            let add = &merge.values[simplified_to_original_indices[add_index]];
            let mut remove_indices = simplified_to_original_indices
                .iter()
                .enumerate()
                .skip(1)
                .step_by(2);
            if let Some((remove_index, _)) = remove_indices
                .find(|&(_, original_remove_index)| &merge.values[*original_remove_index] == add)
            {
                // Align the current "add" value to the `remove_index/2`-th diff, then
                // delete the diff pair.
                simplified_to_original_indices.swap(remove_index + 1, add_index);
                simplified_to_original_indices.drain(remove_index..remove_index + 2);
            } else {
                add_index += 2;
            }
        }

        Self {
            new_to_old_indices: simplified_to_original_indices,
            old_len: unsimplified_len,
        }
    }

    /// Returns a `SimplificationMapping` that does nothing.
    pub fn identity(num_sides: usize) -> Self {
        assert!(num_sides > 0);
        let old_len = num_sides * 2 - 1;
        Self {
            new_to_old_indices: (0..old_len).collect_vec(),
            old_len,
        }
    }

    /// Returns true if this mapping does nothing.
    pub fn is_identity(&self) -> bool {
        self.new_to_old_indices.len() == self.old_len
            && self
                .new_to_old_indices
                .iter()
                .enumerate()
                .all(|(index, &old_index)| index == old_index)
    }

    /// Build a `SimplificationMapping` from a `Vec<usize>`. Inverse of [`Self::as_slice`].
    pub fn from_vec(new_to_old_indices: Vec<usize>, old_num_sides: usize) -> Self {
        assert!(
            !new_to_old_indices.len().is_multiple_of(2),
            "should have an odd number of terms"
        );
        Self {
            new_to_old_indices,
            old_len: old_num_sides * 2 - 1,
        }
    }

    /// Convert a `SimplificationMapping` to a `&[usize]`. Inverse of [`Self::from_vec`].
    pub fn as_slice(&self) -> &[usize] {
        &self.new_to_old_indices
    }

    /// Returns the expected number of sides of the old merge.
    pub fn old_num_sides(&self) -> usize {
        self.old_len / 2 + 1
    }

    /// Returns the number of sides that this mapping will produce for the new merge.
    pub fn new_num_sides(&self) -> usize {
        self.new_to_old_indices.len() / 2 + 1
    }

    /// Maps an added term's index in the new merge back to the index in the old merge.
    pub fn get_old_add_index(&self, new_add_index: usize) -> usize {
        self.new_to_old_indices[new_add_index * 2] / 2
    }

    /// Maps a removed term's index in the new merge back to the index in the old merge.
    pub fn get_old_remove_index(&self, new_remove_index: usize) -> usize {
        self.new_to_old_indices[new_remove_index * 2 + 1] / 2
    }

    /// Returns a `SimplificationMapping` that would sort the terms of the merge.
    ///
    /// Sorting a merge's terms is useful because it provides a canonical form
    /// for the merge which is independent of term ordering. Added terms and
    /// removed terms are sorted separately, ensuring the sorted merge is
    /// semantically equivalent to the original merge.
    pub fn sorted_order<T>(merge: &Merge<T>) -> Self
    where
        T: Ord,
    {
        let mut adds = (0..merge.num_sides()).collect_vec();
        let mut removes = (0..merge.num_sides() - 1).collect_vec();
        adds.sort_by_key(|&index| merge.get_add(index));
        removes.sort_by_key(|&index| merge.get_remove(index));

        let mut sorted_to_original_indices = Vec::with_capacity(adds.len() + removes.len());
        for i in 0..removes.len() {
            sorted_to_original_indices.push(2 * adds[i]);
            sorted_to_original_indices.push(2 * removes[i] + 1);
        }
        sorted_to_original_indices.push(2 * adds.last().copied().expect("merge always has an add"));

        let old_len = sorted_to_original_indices.len();
        Self {
            new_to_old_indices: sorted_to_original_indices,
            old_len,
        }
    }

    /// Inverts a `SimplificationMapping`.
    ///
    /// Panics if `self` is not a permutation.
    pub fn invert(&self) -> Self {
        assert_eq!(
            self.new_num_sides(),
            self.old_num_sides(),
            "must be a permutation"
        );
        // Use `usize::MAX` as a placeholder for an unset index.
        let mut old_to_new_indices = vec![usize::MAX; self.old_len];
        for (index, &old_index) in self.new_to_old_indices.iter().enumerate() {
            let new_index = &mut old_to_new_indices[old_index];
            assert!(
                *new_index == usize::MAX,
                "old index should only map to one new index"
            );
            *new_index = index;
        }
        Self {
            new_to_old_indices: old_to_new_indices,
            old_len: self.new_to_old_indices.len(),
        }
    }

    /// Returns a mapping which is equivalent to applying `self`, then applying `other`.
    pub fn then(&self, other: &Self) -> Self {
        assert_eq!(self.new_to_old_indices.len(), other.old_len);
        let new_to_old_indices = other
            .new_to_old_indices
            .iter()
            .copied()
            .map(|index| self.new_to_old_indices[index])
            .collect_vec();
        Self {
            new_to_old_indices,
            old_len: self.old_len,
        }
    }
}

/// Helper for consuming items from an iterator and then creating a `Merge`.
///
/// By not collecting directly into `Merge`, we can avoid creating invalid
/// instances of it. If we had `Merge::from_iter()` we would need to allow it to
/// accept iterators of any length (including 0). We couldn't make it panic on
/// even lengths because we can get passed such iterators from e.g.
/// `Option::from_iter()`. By collecting into `MergeBuilder` instead, we move
/// the checking until after `from_iter()` (to `MergeBuilder::build()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeBuilder<T> {
    values: SmallVec<[T; 1]>,
}

impl<T> Default for MergeBuilder<T> {
    fn default() -> Self {
        Self {
            values: Default::default(),
        }
    }
}

impl<T> MergeBuilder<T> {
    /// Requires that exactly one more "adds" than "removes" have been added to
    /// this builder.
    pub fn build(self) -> Merge<T> {
        Merge::from_vec(self.values)
    }
}

impl<T> IntoIterator for Merge<T> {
    type Item = T;
    type IntoIter = smallvec::IntoIter<[T; 1]>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a Merge<T> {
    type Item = &'a T;
    type IntoIter = slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Merge<T> {
    type Item = &'a mut T;
    type IntoIter = slice::IterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<T> FromIterator<T> for MergeBuilder<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut builder = Self::default();
        builder.extend(iter);
        builder
    }
}

impl<T> Extend<T> for MergeBuilder<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        self.values.extend(iter);
    }
}

impl<T> Merge<Option<T>> {
    /// Creates a resolved merge with a value of `None`.
    pub const fn absent() -> Self {
        Self::resolved(None)
    }

    /// Creates a resolved merge with a value of `Some(value)`.
    pub fn normal(value: T) -> Self {
        Self::resolved(Some(value))
    }

    /// Create a `Merge` from a `removes` and `adds`, padding with `None` to
    /// make sure that there is exactly one more `adds` than `removes`.
    pub fn from_legacy_form(
        removes: impl IntoIterator<Item = T>,
        adds: impl IntoIterator<Item = T>,
    ) -> Self {
        let removes = removes.into_iter();
        let mut adds = adds.into_iter().fuse();
        let mut values = smallvec_inline![adds.next()];
        for diff in removes.zip_longest(adds) {
            let (remove, add) = diff.map_any(Some, Some).or_default();
            values.extend([remove, add]);
        }
        Self { values }
    }

    /// Whether this represents a resolved value of `None`.
    pub fn is_absent(&self) -> bool {
        matches!(self.as_resolved(), Some(None))
    }

    /// The opposite of `is_absent()`.
    pub fn is_present(&self) -> bool {
        !self.is_absent()
    }

    /// Returns the value if this is present and non-conflicting.
    pub fn as_normal(&self) -> Option<&T> {
        self.as_resolved()?.as_ref()
    }

    /// The removed values, excluding `None` terms.
    pub fn present_removes(&self) -> impl Iterator<Item = &T> {
        self.removes().flatten()
    }

    /// The added values, excluding `None` terms.
    pub fn present_adds(&self) -> impl Iterator<Item = &T> {
        self.adds().flatten()
    }

    /// Creates lists of `removes` and `adds` from a `Merge` by dropping
    /// `None` values. Note that the conversion is lossy: the order of `None`
    /// values is not preserved when converting back to a `Merge`.
    pub fn into_legacy_form(self) -> (Vec<T>, Vec<T>) {
        // Allocate the maximum size assuming there would be few `None`s.
        let mut removes = Vec::with_capacity(self.values.len() / 2);
        let mut adds = Vec::with_capacity(self.values.len() / 2 + 1);
        let mut values = self.values.into_iter();
        adds.extend(values.next().unwrap());
        while let Some(remove) = values.next() {
            removes.extend(remove);
            adds.extend(values.next().unwrap());
        }
        (removes, adds)
    }
}

impl<T: Clone> Merge<Option<&T>> {
    /// Creates a new merge by cloning inner `Option<&T>`s.
    pub fn cloned(&self) -> Merge<Option<T>> {
        self.map(|value| value.cloned())
    }
}

impl<T> Merge<Merge<T>> {
    /// Flattens a nested merge into a regular merge.
    ///
    /// Let's say we have a 3-way merge of 3-way merges like this:
    ///
    /// ```text
    /// 4 5   7 8
    ///  3     6
    ///    1 2
    ///     0
    /// ```
    ///
    /// Flattening that results in this 9-way merge:
    ///
    /// ```text
    /// 4 5 0 7 8
    ///  3 2 1 6
    /// ```
    pub fn flatten(self) -> Merge<T> {
        let mut outer_values = self.values.into_iter();
        let mut result = outer_values.next().unwrap();
        while let Some(mut remove) = outer_values.next() {
            // Add removes reversed, and with the first element moved last, so we preserve
            // the diffs
            remove.values.rotate_left(1);
            for i in 0..remove.values.len() / 2 {
                remove.values.swap(i * 2, i * 2 + 1);
            }
            result.values.extend(remove.values);
            let add = outer_values.next().unwrap();
            result.values.extend(add.values);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test]
    fn test_diff_map() {
        let diff = Diff::new(1, 2);
        assert_eq!(diff.map(|x| x + 2), Diff::new(3, 4));
    }

    #[test]
    fn test_diff_zip() {
        let diff1 = Diff::new(1, 2);
        let diff2 = Diff::new(3, 4);
        assert_eq!(diff1.zip(diff2), Diff::new((1, 3), (2, 4)));
    }

    #[test]
    fn test_diff_invert() {
        let diff = Diff::new(1, 2);
        assert_eq!(diff.invert(), Diff::new(2, 1));
    }

    #[test]
    fn test_diff_as_ref() {
        let diff = Diff::new(1, 2);
        assert_eq!(diff.as_ref(), Diff::new(&1, &2));
    }

    #[test]
    fn test_diff_into_array() {
        let diff = Diff::new(1, 2);
        assert_eq!(diff.into_array(), [1, 2]);
    }

    #[test]
    fn test_merge_from_diffs() {
        assert_eq!(Merge::from_diffs(1, []), Merge::resolved(1));
        assert_eq!(
            Merge::from_diffs(1, [Diff::new(2, 3)]),
            Merge::from_vec(vec![1, 2, 3])
        );
        assert_eq!(
            Merge::from_diffs(1, [Diff::new(2, 3), Diff::new(4, 5)]),
            Merge::from_vec(vec![1, 2, 3, 4, 5])
        );
    }

    fn c<T: Clone>(terms: &[T]) -> Merge<T> {
        Merge::from_vec(terms.to_vec())
    }

    #[test_case(SameChange::Keep)]
    #[test_case(SameChange::Accept)]
    fn test_trivial_merge(same_change: SameChange) {
        let accept_same_change = same_change == SameChange::Accept;
        let merge = |values| trivial_merge(values, same_change);
        assert_eq!(merge(&[0]), Some(&0));
        assert_eq!(merge(&[0, 0, 0]), Some(&0));
        assert_eq!(merge(&[0, 0, 1]), Some(&1));
        assert_eq!(merge(&[0, 1, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 1]), Some(&0));
        assert_eq!(merge(&[0, 1, 2]), None);
        assert_eq!(merge(&[0, 0, 0, 0, 0]), Some(&0));
        assert_eq!(merge(&[0, 0, 0, 0, 1]), Some(&1));
        assert_eq!(merge(&[0, 0, 0, 1, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 0, 0, 1, 1]), Some(&0));
        assert_eq!(merge(&[0, 0, 0, 1, 2]), None);
        assert_eq!(merge(&[0, 0, 1, 0, 0]), Some(&1));
        assert_eq!(merge(&[0, 0, 1, 0, 1]), accept_same_change.then_some(&1));
        assert_eq!(merge(&[0, 0, 1, 0, 2]), None);
        assert_eq!(merge(&[0, 0, 1, 1, 0]), Some(&0));
        assert_eq!(merge(&[0, 0, 1, 1, 1]), Some(&1));
        assert_eq!(merge(&[0, 0, 1, 1, 2]), Some(&2));
        assert_eq!(merge(&[0, 0, 1, 2, 0]), None);
        assert_eq!(merge(&[0, 0, 1, 2, 1]), accept_same_change.then_some(&1));
        assert_eq!(merge(&[0, 0, 1, 2, 2]), Some(&1));
        assert_eq!(merge(&[0, 0, 1, 2, 3]), None);
        assert_eq!(merge(&[0, 1, 0, 0, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 0, 0, 1]), Some(&0));
        assert_eq!(merge(&[0, 1, 0, 0, 2]), None);
        assert_eq!(merge(&[0, 1, 0, 1, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 0, 1, 1]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 0, 1, 2]), None);
        assert_eq!(merge(&[0, 1, 0, 2, 0]), None);
        assert_eq!(merge(&[0, 1, 0, 2, 1]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 0, 2, 2]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 0, 2, 3]), None);
        assert_eq!(merge(&[0, 1, 1, 0, 0]), Some(&0));
        assert_eq!(merge(&[0, 1, 1, 0, 1]), Some(&1));
        assert_eq!(merge(&[0, 1, 1, 0, 2]), Some(&2));
        assert_eq!(merge(&[0, 1, 1, 1, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 1, 1, 1]), Some(&0));
        assert_eq!(merge(&[0, 1, 1, 1, 2]), None);
        assert_eq!(merge(&[0, 1, 1, 2, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 1, 2, 1]), None);
        assert_eq!(merge(&[0, 1, 1, 2, 2]), Some(&0));
        assert_eq!(merge(&[0, 1, 1, 2, 3]), None);
        assert_eq!(merge(&[0, 1, 2, 0, 0]), None);
        assert_eq!(merge(&[0, 1, 2, 0, 1]), Some(&2));
        assert_eq!(merge(&[0, 1, 2, 0, 2]), accept_same_change.then_some(&2));
        assert_eq!(merge(&[0, 1, 2, 0, 3]), None);
        assert_eq!(merge(&[0, 1, 2, 1, 0]), None);
        assert_eq!(merge(&[0, 1, 2, 1, 1]), None);
        assert_eq!(merge(&[0, 1, 2, 1, 2]), None);
        assert_eq!(merge(&[0, 1, 2, 1, 3]), None);
        assert_eq!(merge(&[0, 1, 2, 2, 0]), accept_same_change.then_some(&0));
        assert_eq!(merge(&[0, 1, 2, 2, 1]), Some(&0));
        assert_eq!(merge(&[0, 1, 2, 2, 2]), None);
        assert_eq!(merge(&[0, 1, 2, 2, 3]), None);
        assert_eq!(merge(&[0, 1, 2, 3, 0]), None);
        assert_eq!(merge(&[0, 1, 2, 3, 1]), None);
        assert_eq!(merge(&[0, 1, 2, 3, 2]), None);
        assert_eq!(merge(&[0, 1, 2, 3, 3]), None);
        assert_eq!(merge(&[0, 1, 2, 3, 4]), None);
    }

    #[test]
    fn test_legacy_form_conversion() {
        fn test_equivalent<T>(legacy_form: (Vec<T>, Vec<T>), merge: Merge<Option<T>>)
        where
            T: Clone + PartialEq + std::fmt::Debug,
        {
            assert_eq!(merge.clone().into_legacy_form(), legacy_form);
            assert_eq!(Merge::from_legacy_form(legacy_form.0, legacy_form.1), merge);
        }
        // Non-conflict
        test_equivalent(
            (vec![], vec![0]),
            Merge::from_removes_adds(vec![], vec![Some(0)]),
        );
        // Regular 3-way conflict
        test_equivalent(
            (vec![0], vec![1, 2]),
            Merge::from_removes_adds(vec![Some(0)], vec![Some(1), Some(2)]),
        );
        // Modify/delete conflict
        test_equivalent(
            (vec![0], vec![1]),
            Merge::from_removes_adds(vec![Some(0)], vec![Some(1), None]),
        );
        // Add/add conflict
        test_equivalent(
            (vec![], vec![0, 1]),
            Merge::from_removes_adds(vec![None], vec![Some(0), Some(1)]),
        );
        // 5-way conflict
        test_equivalent(
            (vec![0, 1], vec![2, 3, 4]),
            Merge::from_removes_adds(vec![Some(0), Some(1)], vec![Some(2), Some(3), Some(4)]),
        );
        // 5-way delete/delete conflict
        test_equivalent(
            (vec![0, 1], vec![]),
            Merge::from_removes_adds(vec![Some(0), Some(1)], vec![None, None, None]),
        );
    }

    #[test]
    fn test_as_resolved() {
        assert_eq!(
            Merge::from_removes_adds(vec![], vec![0]).as_resolved(),
            Some(&0)
        );
        // Even a trivially resolvable merge is not resolved
        assert_eq!(
            Merge::from_removes_adds(vec![0], vec![0, 1]).as_resolved(),
            None
        );
    }

    #[test]
    fn test_get_simplified_mapping() {
        fn get_simplified_mapping(merge: Merge<u32>) -> Vec<usize> {
            SimplificationMapping::for_merge(&merge).new_to_old_indices
        }

        // 1-way merge
        assert_eq!(get_simplified_mapping(c(&[0])), vec![0]);
        // 3-way merge
        assert_eq!(get_simplified_mapping(c(&[0, 0, 0])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0])), vec![0, 1, 2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1])), vec![0]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2])), vec![0, 1, 2]);
        // 5-way merge
        assert_eq!(get_simplified_mapping(c(&[0, 0, 0, 0, 0])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 0, 0, 1])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 0, 1, 0])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 0, 1, 1])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 0, 1, 2])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1, 0, 0])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1, 0, 1])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1, 0, 2])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1, 1, 0])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1, 1, 1])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 1, 1, 2])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 2, 1, 0])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 2, 1, 1])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 2, 1, 2])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 0, 2, 1, 3])), vec![2, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0, 0, 0])), vec![4, 1, 2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0, 0, 1])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0, 0, 2])), vec![4, 1, 2]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 0, 1, 0])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0, 1, 1])), vec![0, 3, 2]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 0, 1, 2])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 0, 2, 0])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0, 2, 1])), vec![0, 3, 2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 0, 2, 2])), vec![0, 1, 2]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 0, 2, 3])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 0, 0])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 0, 1])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 0, 2])), vec![4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 1, 0])), vec![0, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 1, 1])), vec![0]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 1, 2])), vec![0, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 2, 0])), vec![0, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 2, 1])), vec![0, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 2, 2])), vec![0]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 1, 2, 3])), vec![0, 3, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 0, 0])), vec![4, 1, 2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 0, 1])), vec![2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 0, 2])), vec![4, 1, 2]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 0, 3])), vec![4, 1, 2]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 1, 0])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 1, 1])), vec![0, 3, 2]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 1, 2])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 1, 3])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 2, 0])), vec![0, 1, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 2, 1])), vec![0]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 2, 2])), vec![0, 1, 4]);
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 2, 3])), vec![0, 1, 4]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 3, 0])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[0, 1, 2, 3, 1])), vec![0, 3, 2]);
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 3, 2])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 3, 4, 5, 1])),
            vec![0, 3, 4, 5, 2]
        );
        assert_eq!(
            get_simplified_mapping(c(&[0, 1, 2, 3, 4])),
            vec![0, 1, 2, 3, 4]
        );
        assert_eq!(get_simplified_mapping(c(&[2, 0, 3, 1, 1])), vec![0, 1, 2]);
    }

    #[test]
    fn test_replace_canceled_terms() {
        // 1-way merge
        assert_eq!(c(&[0]).replace_canceled_terms(9), c(&[0]));
        // 3-way merge
        assert_eq!(c(&[0, 0, 0]).replace_canceled_terms(9), c(&[9, 9, 0]));
        assert_eq!(c(&[1, 0, 0]).replace_canceled_terms(9), c(&[1, 9, 9]));
        assert_eq!(c(&[1, 0, 2]).replace_canceled_terms(9), c(&[1, 0, 2]));
        // 5-way merge
        assert_eq!(
            c(&[0, 1, 2, 3, 1]).replace_canceled_terms(9),
            c(&[0, 9, 2, 3, 9])
        );
        assert_eq!(
            c(&[0, 1, 1, 0, 2]).replace_canceled_terms(9),
            c(&[9, 9, 9, 9, 2])
        );
        assert_eq!(
            c(&[0, 1, 2, 3, 4]).replace_canceled_terms(9),
            c(&[0, 1, 2, 3, 4])
        );
    }

    #[test]
    fn test_simplify() {
        // 1-way merge
        assert_eq!(c(&[0]).simplify(), c(&[0]));
        // 3-way merge
        assert_eq!(c(&[0, 0, 0]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 0, 1]).simplify(), c(&[1]));
        assert_eq!(c(&[1, 0, 0]).simplify(), c(&[1]));
        assert_eq!(c(&[1, 0, 1]).simplify(), c(&[1, 0, 1]));
        assert_eq!(c(&[1, 0, 2]).simplify(), c(&[1, 0, 2]));
        // 5-way merge
        assert_eq!(c(&[0, 0, 0, 0, 0]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 0, 0, 0, 1]).simplify(), c(&[1]));
        assert_eq!(c(&[0, 0, 0, 1, 0]).simplify(), c(&[0, 1, 0]));
        assert_eq!(c(&[0, 0, 0, 1, 1]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 0, 0, 1, 2]).simplify(), c(&[0, 1, 2]));
        assert_eq!(c(&[0, 0, 1, 0, 0]).simplify(), c(&[1]));
        assert_eq!(c(&[0, 0, 1, 0, 1]).simplify(), c(&[1, 0, 1]));
        assert_eq!(c(&[0, 0, 1, 0, 2]).simplify(), c(&[1, 0, 2]));
        assert_eq!(c(&[0, 0, 1, 1, 0]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 0, 1, 1, 1]).simplify(), c(&[1]));
        assert_eq!(c(&[0, 0, 1, 1, 2]).simplify(), c(&[2]));
        assert_eq!(c(&[0, 0, 2, 1, 0]).simplify(), c(&[2, 1, 0]));
        assert_eq!(c(&[0, 0, 2, 1, 1]).simplify(), c(&[2]));
        assert_eq!(c(&[0, 0, 2, 1, 2]).simplify(), c(&[2, 1, 2]));
        assert_eq!(c(&[0, 0, 2, 1, 3]).simplify(), c(&[2, 1, 3]));
        assert_eq!(c(&[0, 1, 0, 0, 0]).simplify(), c(&[0, 1, 0]));
        assert_eq!(c(&[0, 1, 0, 0, 1]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 1, 0, 0, 2]).simplify(), c(&[2, 1, 0]));
        assert_eq!(c(&[0, 1, 0, 1, 0]).simplify(), c(&[0, 1, 0, 1, 0]));
        assert_eq!(c(&[0, 1, 0, 1, 1]).simplify(), c(&[0, 1, 0]));
        assert_eq!(c(&[0, 1, 0, 1, 2]).simplify(), c(&[0, 1, 0, 1, 2]));
        assert_eq!(c(&[0, 1, 0, 2, 0]).simplify(), c(&[0, 1, 0, 2, 0]));
        assert_eq!(c(&[0, 1, 0, 2, 1]).simplify(), c(&[0, 2, 0]));
        assert_eq!(c(&[0, 1, 0, 2, 2]).simplify(), c(&[0, 1, 0]));
        assert_eq!(c(&[0, 1, 0, 2, 3]).simplify(), c(&[0, 1, 0, 2, 3]));
        assert_eq!(c(&[0, 1, 1, 0, 0]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 1, 1, 0, 1]).simplify(), c(&[1]));
        assert_eq!(c(&[0, 1, 1, 0, 2]).simplify(), c(&[2]));
        assert_eq!(c(&[0, 1, 1, 1, 0]).simplify(), c(&[0, 1, 0]));
        assert_eq!(c(&[0, 1, 1, 1, 1]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 1, 1, 1, 2]).simplify(), c(&[0, 1, 2]));
        assert_eq!(c(&[0, 1, 1, 2, 0]).simplify(), c(&[0, 2, 0]));
        assert_eq!(c(&[0, 1, 1, 2, 1]).simplify(), c(&[0, 2, 1]));
        assert_eq!(c(&[0, 1, 1, 2, 2]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 1, 1, 2, 3]).simplify(), c(&[0, 2, 3]));
        assert_eq!(c(&[0, 1, 2, 0, 0]).simplify(), c(&[0, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 0, 1]).simplify(), c(&[2]));
        assert_eq!(c(&[0, 1, 2, 0, 2]).simplify(), c(&[2, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 0, 3]).simplify(), c(&[3, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 1, 0]).simplify(), c(&[0, 1, 2, 1, 0]));
        assert_eq!(c(&[0, 1, 2, 1, 1]).simplify(), c(&[0, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 1, 2]).simplify(), c(&[0, 1, 2, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 1, 3]).simplify(), c(&[0, 1, 2, 1, 3]));
        assert_eq!(c(&[0, 1, 2, 2, 0]).simplify(), c(&[0, 1, 0]));
        assert_eq!(c(&[0, 1, 2, 2, 1]).simplify(), c(&[0]));
        assert_eq!(c(&[0, 1, 2, 2, 2]).simplify(), c(&[0, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 2, 3]).simplify(), c(&[0, 1, 3]));
        assert_eq!(c(&[0, 1, 2, 3, 0]).simplify(), c(&[0, 1, 2, 3, 0]));
        assert_eq!(c(&[0, 1, 2, 3, 1]).simplify(), c(&[0, 3, 2]));
        assert_eq!(c(&[0, 1, 2, 3, 2]).simplify(), c(&[0, 1, 2, 3, 2]));
        assert_eq!(c(&[0, 1, 2, 3, 3]).simplify(), c(&[0, 1, 2]));
        assert_eq!(c(&[0, 1, 2, 3, 4]).simplify(), c(&[0, 1, 2, 3, 4]));
        assert_eq!(c(&[0, 1, 2, 3, 4, 5, 1]).simplify(), c(&[0, 3, 4, 5, 2]));
    }

    #[test]
    fn test_update_from_simplified() {
        fn update(unsimplified: Merge<u32>, simplified: Merge<u32>) -> Merge<u32> {
            let mapping = SimplificationMapping::for_merge(&unsimplified);
            unsimplified.update_from_simplified(simplified, &mapping)
        }

        // 1-way merge
        assert_eq!(update(c(&[0]), c(&[1])), c(&[1]));
        // 3-way merge
        assert_eq!(update(c(&[0, 0, 0]), c(&[1])), c(&[0, 0, 1]));
        assert_eq!(update(c(&[1, 0, 0]), c(&[2])), c(&[2, 0, 0]));
        assert_eq!(update(c(&[1, 0, 2]), c(&[2, 1, 3])), c(&[2, 1, 3]));
        // 5-way merge
        assert_eq!(update(c(&[0, 0, 0, 0, 0]), c(&[1])), c(&[0, 0, 0, 0, 1]));
        assert_eq!(
            update(c(&[0, 0, 0, 1, 0]), c(&[2, 3, 1])),
            c(&[0, 0, 2, 3, 1])
        );
        assert_eq!(
            update(c(&[0, 1, 0, 0, 0]), c(&[2, 3, 1])),
            c(&[0, 3, 1, 0, 2])
        );
        assert_eq!(
            update(c(&[2, 0, 3, 1, 4]), c(&[3, 1, 4, 2, 5])),
            c(&[3, 1, 4, 2, 5])
        );

        assert_eq!(c(&[0, 0, 3, 1, 3, 2, 4]).simplify(), c(&[3, 1, 3, 2, 4]));
        // Check that the `3`s are replaced correctly and that `4` ends up in the
        // correct position.
        assert_eq!(
            update(c(&[0, 0, 3, 1, 3, 2, 4]), c(&[10, 1, 11, 2, 4])),
            c(&[0, 0, 10, 1, 11, 2, 4])
        );
    }

    #[test]
    fn test_merge_invariants() {
        fn check_invariants(terms: &[u32]) {
            let merge = Merge::from_vec(terms.to_vec());
            // `simplify()` is idempotent
            assert_eq!(
                merge.simplify().simplify(),
                merge.simplify(),
                "simplify() not idempotent for {merge:?}"
            );
            // `resolve_trivial()` is unaffected by `simplify()`
            assert_eq!(
                merge.simplify().resolve_trivial(SameChange::Accept),
                merge.resolve_trivial(SameChange::Accept),
                "simplify() changed result of resolve_trivial() for {merge:?}"
            );
        }
        // 1-way merge
        check_invariants(&[0]);
        for i in 0..=1 {
            for j in 0..=i + 1 {
                // 3-way merge
                check_invariants(&[i, 0, j]);
                for k in 0..=j + 1 {
                    for l in 0..=k + 1 {
                        // 5-way merge
                        check_invariants(&[0, i, j, k, l]);
                    }
                }
            }
        }
    }

    #[test]
    fn test_swap_remove() {
        let mut x = c(&[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(x.swap_remove(0, 1), (1, 2));
        assert_eq!(x, c(&[0, 5, 6, 3, 4]));
        assert_eq!(x.swap_remove(1, 0), (3, 0));
        assert_eq!(x, c(&[4, 5, 6]));
        assert_eq!(x.swap_remove(0, 1), (5, 6));
        assert_eq!(x, c(&[4]));
    }

    #[test]
    fn test_iter() {
        // 1-way merge
        assert_eq!(c(&[1]).iter().collect_vec(), vec![&1]);
        // 5-way merge
        assert_eq!(
            c(&[1, 2, 3, 4, 5]).iter().collect_vec(),
            vec![&1, &2, &3, &4, &5]
        );
    }

    #[test]
    fn test_from_iter() {
        // 1-way merge
        assert_eq!(MergeBuilder::from_iter([1]).build(), c(&[1]));
        // 5-way merge
        assert_eq!(
            MergeBuilder::from_iter([1, 2, 3, 4, 5]).build(),
            c(&[1, 2, 3, 4, 5])
        );
    }

    #[test]
    #[should_panic]
    fn test_from_iter_empty() {
        MergeBuilder::from_iter([1; 0]).build();
    }

    #[test]
    #[should_panic]
    fn test_from_iter_even() {
        MergeBuilder::from_iter([1, 2]).build();
    }

    #[test]
    fn test_extend() {
        // 1-way merge
        let mut builder: MergeBuilder<i32> = Default::default();
        builder.extend([1]);
        assert_eq!(builder.build(), c(&[1]));
        // 5-way merge
        let mut builder: MergeBuilder<i32> = Default::default();
        builder.extend([1, 2]);
        builder.extend([3, 4, 5]);
        assert_eq!(builder.build(), c(&[1, 2, 3, 4, 5]));
    }

    #[test]
    fn test_map() {
        fn increment(i: &i32) -> i32 {
            i + 1
        }
        // 1-way merge
        assert_eq!(c(&[1]).map(increment), c(&[2]));
        // 3-way merge
        assert_eq!(c(&[1, 3, 5]).map(increment), c(&[2, 4, 6]));
    }

    #[test]
    fn test_try_map() {
        fn sqrt(i: &i32) -> Result<i32, ()> {
            if *i >= 0 {
                Ok(f64::from(*i).sqrt() as i32)
            } else {
                Err(())
            }
        }
        // 1-way merge
        assert_eq!(c(&[1]).try_map(sqrt), Ok(c(&[1])));
        assert_eq!(c(&[-1]).try_map(sqrt), Err(()));
        // 3-way merge
        assert_eq!(c(&[1, 4, 9]).try_map(sqrt), Ok(c(&[1, 2, 3])));
        assert_eq!(c(&[-1, 4, 9]).try_map(sqrt), Err(()));
        assert_eq!(c(&[1, -4, 9]).try_map(sqrt), Err(()));
    }

    #[test]
    fn test_flatten() {
        // 1-way merge of 1-way merge
        assert_eq!(c(&[c(&[0])]).flatten(), c(&[0]));
        // 1-way merge of 3-way merge
        assert_eq!(c(&[c(&[0, 1, 2])]).flatten(), c(&[0, 1, 2]));
        // 3-way merge of 1-way merges
        assert_eq!(c(&[c(&[0]), c(&[1]), c(&[2])]).flatten(), c(&[0, 1, 2]));
        // 3-way merge of 3-way merges
        assert_eq!(
            c(&[c(&[0, 1, 2]), c(&[3, 4, 5]), c(&[6, 7, 8])]).flatten(),
            c(&[0, 1, 2, 5, 4, 3, 6, 7, 8])
        );
    }

    #[test]
    fn test_zip() {
        // Zip of 1-way merges
        assert_eq!(c(&[1]).zip(c(&[2])), c(&[(1, 2)]));
        // Zip of 3-way merges
        assert_eq!(
            c(&[1, 2, 3]).zip(c(&[4, 5, 6])),
            c(&[(1, 4), (2, 5), (3, 6)])
        );
    }

    #[test]
    fn test_unzip() {
        // 1-way merge
        assert_eq!(c(&[(1, 2)]).unzip(), (c(&[1]), c(&[2])));
        // 3-way merge
        assert_eq!(
            c(&[(1, 4), (2, 5), (3, 6)]).unzip(),
            (c(&[1, 2, 3]), c(&[4, 5, 6]))
        );
    }

    #[test]
    fn test_simplified_mapping_then() {
        // Identity then identity is identity.
        for n in 1..=5 {
            let mapping = SimplificationMapping::identity(n);
            assert!(mapping.then(&mapping).is_identity());
        }

        let mapping_1 = SimplificationMapping {
            new_to_old_indices: vec![2, 1, 4, 3, 0],
            old_len: 5,
        };
        let mapping_2 = SimplificationMapping {
            new_to_old_indices: vec![2, 1, 0],
            old_len: 5,
        };

        // Identity combined with anything else returns the other mapping.
        assert_eq!(
            SimplificationMapping::identity(3).then(&mapping_1),
            mapping_1
        );
        assert_eq!(
            SimplificationMapping::identity(3).then(&mapping_2),
            mapping_2
        );
        assert_eq!(
            mapping_1.then(&SimplificationMapping::identity(3)),
            mapping_1
        );
        assert_eq!(
            mapping_2.then(&SimplificationMapping::identity(2)),
            mapping_2
        );

        // Test combining two mappings.
        let combined_mapping = mapping_1.then(&mapping_2);
        assert_eq!(combined_mapping.old_num_sides(), 3);
        assert_eq!(combined_mapping.new_num_sides(), 2);
        assert_eq!(
            combined_mapping,
            SimplificationMapping {
                new_to_old_indices: vec![4, 1, 2],
                old_len: 5,
            }
        );
    }

    #[test]
    fn test_simplified_mapping_sorted_order() {
        fn sorted<T: Clone + Ord>(merge: Merge<T>) -> Merge<T> {
            let sorted = SimplificationMapping::sorted_order(&merge);
            merge.simplify_with_mapping(&sorted)
        }

        // Leaves already-sorted merges as-is.
        assert_eq!(sorted(c(&[0])), c(&[0]));
        assert_eq!(sorted(c(&[0, 1, 2])), c(&[0, 1, 2]));
        assert_eq!(sorted(c(&[0, 1, 2, 3, 4])), c(&[0, 1, 2, 3, 4]));
        assert_eq!(sorted(c(&[0, 0, 1, 1, 2])), c(&[0, 0, 1, 1, 2]));
        // Sorts adds separately from removes.
        assert_eq!(sorted(c(&[2, 1, 0])), c(&[0, 1, 2]));
        assert_eq!(sorted(c(&[4, 3, 2, 1, 0])), c(&[0, 1, 2, 3, 4]));
        assert_eq!(sorted(c(&[2, 4, 1, 3, 0])), c(&[0, 3, 1, 4, 2]));
        assert_eq!(sorted(c(&[1, 3, 2, 4, 0])), c(&[0, 3, 1, 4, 2]));
        assert_eq!(sorted(c(&[0, 3, 1, 4, 2])), c(&[0, 3, 1, 4, 2]));
        assert_eq!(sorted(c(&[2, 0, 3, 1, 4])), c(&[2, 0, 3, 1, 4]));
        assert_eq!(sorted(c(&[2, 3, 0, 2, 0])), c(&[0, 2, 0, 3, 2]));
        // Equivalent merges give the same sorted order.
        assert_eq!(sorted(c(&[0, 1, 2])), sorted(c(&[2, 1, 0])));
        assert_eq!(sorted(c(&[0, 2, 1])), sorted(c(&[1, 2, 0])));
        assert_eq!(sorted(c(&[3, 1, 0, 2, 0])), sorted(c(&[0, 2, 3, 1, 0])));
        assert_eq!(sorted(c(&[3, 0, 1, 0, 2])), sorted(c(&[2, 0, 3, 0, 1])));
    }

    #[test]
    fn test_simplified_mapping_invert() {
        // Inverting an identity mapping is a no-op.
        assert_eq!(
            SimplificationMapping::identity(1).invert(),
            SimplificationMapping::identity(1)
        );
        assert_eq!(
            SimplificationMapping::identity(2).invert(),
            SimplificationMapping::identity(2)
        );
        assert_eq!(
            SimplificationMapping::identity(3).invert(),
            SimplificationMapping::identity(3)
        );

        // Perform a series of tests using the mappings that would sort the
        // following merges (sorting always produces an invertible mapping).
        let test_merges = &[
            c(&[0]),
            c(&[0, 1, 2]),
            c(&[0, 2, 1]),
            c(&[2, 1, 0]),
            c(&[0, 0, 1, 1, 2]),
            c(&[0, 1, 2, 3, 4]),
            c(&[0, 3, 1, 4, 2]),
            c(&[1, 3, 2, 4, 0]),
            c(&[2, 0, 3, 1, 4]),
            c(&[2, 3, 0, 2, 0]),
            c(&[2, 4, 1, 3, 0]),
            c(&[3, 0, 1, 0, 2]),
            c(&[3, 1, 0, 2, 0]),
            c(&[4, 3, 2, 1, 0]),
        ];
        for merge in test_merges {
            let mapping = SimplificationMapping::sorted_order(merge);

            // Inverting a mapping twice returns the same mapping.
            assert_eq!(mapping.invert().invert(), mapping);

            // A mapping combined with its inverse returns the identity mapping.
            assert_eq!(
                mapping.then(&mapping.invert()),
                SimplificationMapping::identity(merge.num_sides())
            );
            assert_eq!(
                mapping.invert().then(&mapping),
                SimplificationMapping::identity(merge.num_sides())
            );

            // Applying a mapping and an inverted mapping returns the original merge.
            assert_eq!(
                &merge
                    .simplify_with_mapping(&mapping)
                    .simplify_with_mapping(&mapping.invert()),
                merge
            );
            assert_eq!(
                &merge
                    .simplify_with_mapping(&mapping.invert())
                    .simplify_with_mapping(&mapping),
                merge
            );
        }
    }
}
