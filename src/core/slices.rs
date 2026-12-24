//! Columns of texts and of byte strings.

use std::borrow::Borrow;
use std::fmt::{self, Debug};
use std::hash::Hash;
use std::ops::Range;

use super::error::{ProtiumError, Result};

/// The values of a text column.
pub type StringColumn = SliceColumn<str>;
/// The values of a column of byte strings.
pub type BytesColumn = SliceColumn<[u8]>;

/// Texts (`str`) or byte strings (`[u8]`), one after the other in a single buffer.
///
/// This is how Arrow keeps them too, so converting does not touch the single values.
/// A column can hold 4 GiB; whatever adds to it returns an error beyond that.
///
/// ```
/// use protium::StringColumn;
///
/// let mut names = StringColumn::from_values(["Ada", "Grace"])?;
/// names.push("Edsger")?;
/// assert_eq!(names.get(1), Some("Grace"));
/// assert_eq!(names.iter().map(str::len).sum::<usize>(), 14);
/// # Ok::<(), protium::ProtiumError>(())
/// ```
pub struct SliceColumn<T: Slice + ?Sized> {
    /// Where every value starts and the last one ends: 0 first, then in ascending order
    /// up to the length of `data`.
    offsets: Vec<u32>,
    data: T::Owned,
}

/// What a [`SliceColumn`] can hold: `str` and `[u8]`.
pub trait Slice: sealed::Slice {}

impl Slice for str {}
impl Slice for [u8] {}

mod sealed {
    use super::*;

    pub trait Slice:
        ToOwned<Owned: Clone + Default + PartialEq> + Debug + Eq + Hash + Ord + 'static
    {
        fn as_bytes(&self) -> &[u8];
        /// The values between two offsets. Nothing if the range is not valid.
        fn part(data: &Self::Owned, range: Range<usize>) -> &Self;
        fn append(data: &mut Self::Owned, value: &Self);
        fn with_capacity(bytes: usize) -> Self::Owned;
        fn into_bytes(data: Self::Owned) -> Vec<u8>;
        /// `None` if the values between the `offsets` are not valid.
        fn from_bytes(data: Vec<u8>, offsets: &[u32]) -> Option<Self::Owned>;
    }

    impl Slice for str {
        fn as_bytes(&self) -> &[u8] {
            self.as_bytes()
        }
        fn part(data: &String, range: Range<usize>) -> &str {
            data.get(range).unwrap_or_default()
        }
        fn append(data: &mut String, value: &str) {
            data.push_str(value);
        }
        fn with_capacity(bytes: usize) -> String {
            String::with_capacity(bytes)
        }
        fn into_bytes(data: String) -> Vec<u8> {
            data.into_bytes()
        }
        fn from_bytes(data: Vec<u8>, offsets: &[u32]) -> Option<String> {
            let ascii = data.is_ascii();
            let data = String::from_utf8(data).ok()?;
            let mut offsets = offsets.iter();
            let whole = ascii || offsets.all(|&o| data.is_char_boundary(o as usize));
            whole.then_some(data)
        }
    }

    impl Slice for [u8] {
        fn as_bytes(&self) -> &[u8] {
            self
        }
        fn part(data: &Vec<u8>, range: Range<usize>) -> &[u8] {
            data.get(range).unwrap_or_default()
        }
        fn append(data: &mut Vec<u8>, value: &[u8]) {
            data.extend_from_slice(value);
        }
        fn with_capacity(bytes: usize) -> Vec<u8> {
            Vec::with_capacity(bytes)
        }
        fn into_bytes(data: Vec<u8>) -> Vec<u8> {
            data
        }
        fn from_bytes(data: Vec<u8>, _offsets: &[u32]) -> Option<Vec<u8>> {
            Some(data)
        }
    }
}

impl<T: Slice + ?Sized> SliceColumn<T> {
    /// A column without values.
    pub fn new() -> Self {
        Self::with_capacity(0, 0)
    }

    /// A column without values, with room for `values` values of `bytes` bytes in total.
    pub fn with_capacity(values: usize, bytes: usize) -> Self {
        let mut offsets = Vec::with_capacity(values + 1);
        offsets.push(0);
        let data = T::with_capacity(bytes);
        Self { offsets, data }
    }

    /// A column with these values.
    pub fn from_values<V: AsRef<T>>(values: impl IntoIterator<Item = V>) -> Result<Self> {
        let values = values.into_iter();
        let mut column = Self::with_capacity(values.size_hint().0, 0);
        for value in values {
            column.push(value.as_ref())?;
        }
        Ok(column)
    }

    /// A column whose values lie between neighbouring `offsets` in `data`.
    ///
    /// # Errors
    ///
    /// [`ProtiumError::Format`] if the offsets do not start at 0, do not ascend to the
    /// length of `data`, or cut a character of a text.
    pub fn from_parts(offsets: Vec<u32>, data: Vec<u8>) -> Result<Self> {
        let ends =
            offsets.first() == Some(&0) && offsets.last().map(|&o| o as usize) == Some(data.len());
        if !ends || !offsets.is_sorted() {
            return Err(format_error("the offsets do not fit the values"));
        }
        let data = T::from_bytes(data, &offsets)
            .ok_or_else(|| format_error("a text is not valid UTF-8"))?;
        Ok(Self { offsets, data })
    }

    /// The offsets, one more than there are values, and the bytes of all values.
    pub fn into_parts(self) -> (Vec<u32>, Vec<u8>) {
        (self.offsets, T::into_bytes(self.data))
    }

    /// Where every value starts in [`Self::data`], and where the last one ends.
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// All values one after the other.
    pub fn data(&self) -> &T {
        self.data.borrow()
    }

    /// The number of values.
    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    /// Whether there are no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value at `index`.
    pub fn get(&self, index: usize) -> Option<&T> {
        match *self.offsets.get(index..)? {
            [start, end, ..] => Some(self.part(start, end)),
            _ => None,
        }
    }

    fn part(&self, start: u32, end: u32) -> &T {
        T::part(&self.data, start as usize..end as usize)
    }

    /// The values in order.
    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            column: self,
            rows: 0..self.len(),
        }
    }

    /// Add a value at the end.
    pub fn push(&mut self, value: &T) -> Result<()> {
        let end = self.data().as_bytes().len() + value.as_bytes().len();
        self.offsets.push(u32::try_from(end).map_err(too_large)?);
        T::append(&mut self.data, value);
        Ok(())
    }

    /// Add the values of `other` at the end.
    pub fn append(&mut self, other: &Self) -> Result<()> {
        let start = self.data().as_bytes().len();
        let end = start + other.data().as_bytes().len();
        u32::try_from(end).map_err(too_large)?;
        let offsets = other.offsets[1..].iter();
        self.offsets.extend(offsets.map(|&o| start as u32 + o));
        T::append(&mut self.data, other.data());
        Ok(())
    }

    /// The values `rows`, or `None` if there are not that many.
    pub fn slice(&self, rows: Range<usize>) -> Option<Self> {
        let offsets = self.offsets.get(rows.start..rows.end.checked_add(1)?)?;
        let (&start, &end) = (offsets.first()?, offsets.last()?);
        let mut data = T::with_capacity((end - start) as usize);
        T::append(&mut data, self.part(start, end));
        let offsets = offsets.iter().map(|&o| o - start).collect();
        Some(Self { offsets, data })
    }

    /// The values at `indices`, in this order.
    ///
    /// # Errors
    ///
    /// [`ProtiumError::Format`] if there is no value at an index.
    pub fn take(&self, indices: impl ExactSizeIterator<Item = usize> + Clone) -> Result<Self> {
        let mut offsets = Vec::with_capacity(indices.len() + 1);
        let mut end = 0u32;
        offsets.push(end);
        for index in indices.clone() {
            let [from, to, ..] = *self.offsets.get(index..).unwrap_or_default() else {
                return Err(format_error("an index refers to no value"));
            };
            end = end.checked_add(to - from).ok_or_else(|| too_large(()))?;
            offsets.push(end);
        }
        let mut data = T::with_capacity(end as usize);
        for index in indices {
            T::append(
                &mut data,
                self.part(self.offsets[index], self.offsets[index + 1]),
            );
        }
        Ok(Self { offsets, data })
    }
}

fn format_error(message: &str) -> ProtiumError {
    ProtiumError::Format(message.into())
}

fn too_large<E>(_: E) -> ProtiumError {
    format_error("more than 4 GiB of text or binary data in a column")
}

impl<T: Slice + ?Sized> Clone for SliceColumn<T> {
    fn clone(&self) -> Self {
        Self {
            offsets: self.offsets.clone(),
            data: self.data.clone(),
        }
    }
}

impl<T: Slice + ?Sized> Default for SliceColumn<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Slice + ?Sized> Debug for SliceColumn<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self).finish()
    }
}

impl<T: Slice + ?Sized> PartialEq for SliceColumn<T> {
    fn eq(&self, other: &Self) -> bool {
        self.offsets == other.offsets && self.data == other.data
    }
}

impl<T: Slice + ?Sized> Eq for SliceColumn<T> {}

impl From<StringColumn> for BytesColumn {
    /// The texts in UTF-8.
    fn from(texts: StringColumn) -> Self {
        let (offsets, data) = texts.into_parts();
        Self { offsets, data }
    }
}

impl<T: Slice + ?Sized, V: AsRef<T>> PartialEq<Vec<V>> for SliceColumn<T> {
    fn eq(&self, other: &Vec<V>) -> bool {
        self.iter().eq(other.iter().map(V::as_ref))
    }
}

impl<'a, T: Slice + ?Sized> IntoIterator for &'a SliceColumn<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

/// The values of a [`SliceColumn`].
#[derive(Debug)]
pub struct Iter<'a, T: Slice + ?Sized> {
    column: &'a SliceColumn<T>,
    rows: Range<usize>,
}

impl<T: Slice + ?Sized> Clone for Iter<'_, T> {
    fn clone(&self) -> Self {
        Self {
            column: self.column,
            rows: self.rows.clone(),
        }
    }
}

impl<'a, T: Slice + ?Sized> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        self.column.get(self.rows.next()?)
    }

    fn nth(&mut self, n: usize) -> Option<&'a T> {
        self.column.get(self.rows.nth(n)?)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.size_hint()
    }
}

impl<T: Slice + ?Sized> DoubleEndedIterator for Iter<'_, T> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.column.get(self.rows.next_back()?)
    }
}

impl<T: Slice + ?Sized> ExactSizeIterator for Iter<'_, T> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_back() {
        let values = ["", "one", "zwölf", "", "三"];
        let column = StringColumn::from_values(values).unwrap();
        assert_eq!(column.len(), 5);
        assert_eq!(column.iter().collect::<Vec<_>>(), values);
        assert!(column.iter().rev().eq(values.iter().copied().rev()));
        assert_eq!((column.get(2), column.get(5)), (Some("zwölf"), None));
        assert_eq!(column, values.to_vec());
        assert_eq!(format!("{column:?}"), format!("{values:?}"));

        let (offsets, data) = column.clone().into_parts();
        assert_eq!(offsets, [0, 0, 3, 9, 9, 12]);
        assert_eq!(StringColumn::from_parts(offsets, data).unwrap(), column);
        assert_eq!(
            StringColumn::new(),
            StringColumn::from_parts(vec![0], vec![]).unwrap()
        );
    }

    #[test]
    fn parts_of_a_column() {
        let values: [&[u8]; 4] = [&[1, 2], &[], &[255], &[7, 8, 9]];
        let column = BytesColumn::from_values(values).unwrap();
        for start in 0..=4 {
            for end in start..=4 {
                let slice = column.slice(start..end).unwrap();
                assert_eq!(slice, values[start..end].to_vec());
                let mut joined = column.slice(0..start).unwrap();
                joined.append(&slice).unwrap();
                joined.append(&column.slice(end..4).unwrap()).unwrap();
                assert_eq!(joined, column);
            }
        }
        assert_eq!(column.slice(3..5), None);
        assert_eq!(column.slice(4..usize::MAX), None);
        let taken = column.take([3, 1, 3].into_iter()).unwrap();
        assert_eq!(taken, vec![values[3], values[1], values[3]]);
        assert!(column.take([4].into_iter()).is_err());
        assert!(column.take([usize::MAX].into_iter()).is_err());
    }

    #[test]
    fn invalid_parts_are_rejected() {
        let error = |offsets: &[u32], data: &[u8]| {
            StringColumn::from_parts(offsets.to_vec(), data.to_vec()).is_err()
        };
        assert!(error(&[], b""));
        assert!(error(&[1, 2], b"ab"));
        assert!(error(&[0, 1], b"ab"));
        assert!(error(&[0, 3], b"ab"));
        assert!(error(&[0, 2, 1, 2], b"ab"));
        assert!(error(&[0, 1], &[0xff]));
        // Valid UTF-8 as a whole, but not the single texts.
        assert!(error(&[0, 1, 2], "é".as_bytes()));
        assert!(!error(&[0, 2, 3], "éa".as_bytes()));
        assert!(BytesColumn::from_parts(vec![0, 1], vec![0xff]).is_ok());
    }
}
