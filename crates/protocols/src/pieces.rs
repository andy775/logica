//! A list that can grow with a capture. A `Vec` that is full asks for twice its size in one piece
//! and holds both while it copies; the desktop app's allocator refuses about 2 GB in one request
//! and ends the process (issue #403). [`Pieces`] is a list of pieces of a fixed size instead, and
//! knows how much memory it holds, so that decoded data can have a limit.

use std::collections::{VecDeque, vec_deque};
use std::fmt;
use std::iter::Flatten;
use std::mem::{size_of, take};

use serde::de::{Deserialize, Deserializer, SeqAccess, Visitor};
use serde::ser::{Serialize, Serializer};

/// Items in one piece: about 2 MB of frames.
const PIECE: usize = 1 << 14;

/// Memory a value holds besides itself.
pub trait Held {
    fn held(&self) -> usize;
}

/// What an allocation of `bytes` takes: allocators hand out multiples of 16.
pub(crate) fn allocated(bytes: usize) -> usize {
    bytes.next_multiple_of(16)
}

impl Held for logica_core::analog::Point {
    fn held(&self) -> usize {
        0
    }
}

/// Items in the order they were added, in pieces of a fixed size.
#[derive(Clone)]
pub struct Pieces<T> {
    /// None is empty, and none holds more than [`PIECE`].
    pieces: VecDeque<VecDeque<T>>,
    len: usize,
    held: usize,
}

pub type Iter<'a, T> = Flatten<vec_deque::Iter<'a, VecDeque<T>>>;

impl<T> Default for Pieces<T> {
    fn default() -> Self {
        Pieces { pieces: VecDeque::new(), len: 0, held: 0 }
    }
}

impl<T> Pieces<T> {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Memory the items take, with what they hold.
    pub fn bytes(&self) -> usize {
        self.len * size_of::<T>() + self.held
    }
    pub fn iter(&self) -> Iter<'_, T> {
        self.pieces.iter().flatten()
    }
    /// The items from index `from` on.
    pub fn iter_from(&self, from: usize) -> impl Iterator<Item = &T> {
        let (piece, at) = self.find(from);
        let rest = self.pieces.range(piece.min(self.pieces.len())..).flatten();
        rest.skip(at)
    }
    pub fn get(&self, index: usize) -> Option<&T> {
        let (piece, at) = self.find(index);
        self.pieces.get(piece)?.get(at)
    }
    pub fn first(&self) -> Option<&T> {
        self.pieces.front()?.front()
    }
    pub fn last(&self) -> Option<&T> {
        self.pieces.back()?.back()
    }

    /// The index of the first item `before` is false for; the items it is true for come first.
    pub fn partition_point(&self, mut before: impl FnMut(&T) -> bool) -> usize {
        let whole = self.pieces.partition_point(|p| p.back().is_some_and(&mut before));
        let skipped: usize = self.pieces.range(..whole).map(VecDeque::len).sum();
        skipped + self.pieces.get(whole).map_or(0, |p| p.partition_point(before))
    }

    /// The piece that holds `index`, and where in it.
    fn find(&self, index: usize) -> (usize, usize) {
        let mut at = index;
        for (i, p) in self.pieces.iter().enumerate() {
            if at < p.len() {
                return (i, at);
            }
            at -= p.len();
        }
        (self.pieces.len(), 0)
    }
}

impl<T: Held> Pieces<T> {
    pub fn push(&mut self, item: T) {
        self.held += item.held();
        self.len += 1;
        match self.pieces.back_mut() {
            Some(p) if p.len() < PIECE => p.push_back(item),
            last => {
                // a short list stays small; one that filled a piece fills the next too
                let mut p = VecDeque::with_capacity(if last.is_some() { PIECE } else { 4 });
                p.push_back(item);
                self.pieces.push_back(p);
            }
        }
    }

    /// Moves everything of `other` to the end.
    pub fn append(&mut self, other: Pieces<T>) {
        if self.is_empty() {
            *self = other;
        } else {
            self.extend(other);
        }
    }

    pub fn pop_front(&mut self) -> Option<T> {
        let p = self.pieces.front_mut()?;
        let item = p.pop_front()?;
        if p.is_empty() {
            self.pieces.pop_front();
        }
        self.len -= 1;
        self.held -= item.held();
        Some(item)
    }

    /// Keeps the items `keep` says so of, among those from index `from` on.
    pub fn retain_from(&mut self, from: usize, mut keep: impl FnMut(&T) -> bool) {
        let (piece, at) = self.find(from);
        let (mut gone, mut freed) = (0, 0);
        let mut check = |item: &T| {
            let stays = keep(item);
            if !stays {
                gone += 1;
                freed += item.held();
            }
            stays
        };
        for (i, p) in self.pieces.iter_mut().enumerate().skip(piece) {
            let mut tail = if i == piece { p.split_off(at) } else { take(p) };
            tail.retain(&mut check);
            if p.is_empty() { *p = tail } else { p.append(&mut tail) }
        }
        self.pieces.retain(|p| !p.is_empty());
        self.len -= gone;
        self.held -= freed;
    }
}

impl<T> std::ops::Index<usize> for Pieces<T> {
    type Output = T;
    fn index(&self, index: usize) -> &T {
        self.get(index).unwrap_or_else(|| panic!("index {index} in a list of {}", self.len))
    }
}

impl<'a, T> IntoIterator for &'a Pieces<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;
    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<T> IntoIterator for Pieces<T> {
    type Item = T;
    type IntoIter = Flatten<vec_deque::IntoIter<VecDeque<T>>>;
    fn into_iter(self) -> Self::IntoIter {
        self.pieces.into_iter().flatten()
    }
}

impl<T: Held> Extend<T> for Pieces<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        items.into_iter().for_each(|x| self.push(x));
    }
}

impl<T: Held> FromIterator<T> for Pieces<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        let mut p = Pieces::default();
        p.extend(items);
        p
    }
}

/// Equal when the items are, however they are cut into pieces.
impl<T: PartialEq> PartialEq for Pieces<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other)
    }
}

impl<T: fmt::Debug> fmt::Debug for Pieces<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self).finish()
    }
}

/// Written and read as a plain list.
impl<T: Serialize> Serialize for Pieces<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self)
    }
}

impl<'de, T: Held + Deserialize<'de>> Deserialize<'de> for Pieces<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct List<T>(std::marker::PhantomData<T>);
        impl<'de, T: Held + Deserialize<'de>> Visitor<'de> for List<T> {
            type Value = Pieces<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Pieces<T>, A::Error> {
                let mut p = Pieces::default();
                while let Some(x) = seq.next_element()? {
                    p.push(x);
                }
                Ok(p)
            }
        }
        d.deserialize_seq(List(std::marker::PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Held for String {
        fn held(&self) -> usize {
            allocated(self.len())
        }
    }

    fn numbers(n: usize) -> Pieces<String> {
        (0..n).map(|i| i.to_string()).collect()
    }

    #[test]
    fn a_long_list_reads_like_a_vec_and_no_piece_is_longer_than_a_piece() {
        let n = 3 * PIECE + 5;
        let p = numbers(n);
        assert_eq!((p.len(), p.pieces.len(), p.iter().count()), (n, 4, n));
        assert!(p.pieces.iter().all(|x| x.len() <= PIECE && x.capacity() <= PIECE));
        for i in [0, 1, PIECE - 1, PIECE, 2 * PIECE + 7, n - 1] {
            assert_eq!(p[i], i.to_string());
            assert_eq!(p.iter_from(i).next(), Some(&i.to_string()));
            assert_eq!(p.iter_from(i).count(), n - i);
        }
        assert_eq!((p.get(n), p.iter_from(n).next(), p.iter_from(n + 9).next()), (None, None, None));
        assert_eq!((p.first(), p.last()), (Some(&"0".to_string()), Some(&(n - 1).to_string())));
        assert_eq!(p.bytes(), n * (size_of::<String>() + 16));
        let none = numbers(0);
        assert_eq!((none.len(), none.bytes(), none.first(), none.iter_from(3).next()), (0, 0, None, None));
    }

    #[test]
    fn the_first_item_that_is_not_before_is_found_across_pieces() {
        for n in [0, 1, PIECE, 2 * PIECE + 5] {
            let p = numbers(n);
            for at in [0, 1, PIECE - 1, PIECE, PIECE + 1, 2 * PIECE + 4, 3 * PIECE] {
                let found = p.partition_point(|x| x.parse::<usize>().unwrap() < at);
                assert_eq!(found, at.min(n), "{at} of {n}");
            }
        }
        // pieces of a ring capture are not all full
        let mut p = numbers(2 * PIECE + 5);
        p.retain_from(0, |x| x.parse::<usize>().unwrap() >= 100);
        assert_eq!(p.partition_point(|x| x.parse::<usize>().unwrap() < PIECE + 3), PIECE + 3 - 100);
    }

    #[test]
    fn taking_away_keeps_the_order_the_length_and_the_bytes_right() {
        let n = 2 * PIECE + 100;
        let mut p = numbers(n);
        // the front of a ring capture: whole pieces go
        p.retain_from(0, |x| x.parse::<usize>().unwrap() >= PIECE + 10);
        assert_eq!((p.pieces.len(), p.first().unwrap().as_str()), (2, (PIECE + 10).to_string().as_str()));
        // only the odd ones, from the tenth on
        let front: Vec<String> = p.iter().take(10).cloned().collect();
        p.retain_from(10, |x| x.parse::<usize>().unwrap() % 2 == 1);
        assert_eq!(p.iter().take(10).cloned().collect::<Vec<_>>(), front);
        assert!(p.iter().skip(10).all(|x| x.parse::<usize>().unwrap() % 2 == 1));
        assert_eq!((p.len(), p.bytes()), (p.iter().count(), p.iter().count() * (size_of::<String>() + 16)));
        while p.pop_front().is_some() {}
        assert_eq!((p.len(), p.bytes(), p.pieces.len()), (0, 0, 0));
    }

    #[test]
    fn appended_lists_are_one_list_and_are_written_as_one() {
        let mut p = numbers(3);
        p.append(numbers(PIECE + 1));
        p.append(Pieces::default());
        assert_eq!((p.len(), p.pieces.len(), p[3].as_str(), p[4].as_str()), (PIECE + 4, 2, "0", "1"));
        let short = numbers(3);
        let json = serde_json::to_string(&short).unwrap();
        assert_eq!(json, r#"["0","1","2"]"#);
        assert_eq!(serde_json::from_str::<Pieces<String>>(&json).unwrap(), short);
        assert_eq!(format!("{short:?}"), r#"["0", "1", "2"]"#);
        assert_ne!(short, numbers(4));
    }
}
