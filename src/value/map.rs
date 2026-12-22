//! The map value and the set value.
//!
//! A map is its entries, each a key and its value, in the order of the
//! keys; a set is its members, in their order. Neither is ever changed
//! where a program can see it: an update is a new map, or set, and the
//! one it was made from stays as it was. A clone is a count. (A map or
//! a set an update is given away with, that nothing else holds, is
//! changed in place: [`Map::put`], [`Set::put`]. No holder is left to
//! see the old one.)
//!
//! A small map keeps its entries side by side in key order, and finds
//! a key by halving; a large one keeps them in a tree (the B-tree of
//! the crate `imbl`), and a map made from it by one change shares all
//! of the tree but a path from its root with it: the change costs
//! steps that grow with the logarithm of the size, not with the size
//! ([`FLAT_MOST`]). A large map made in one go (`map.from_entries`, a
//! decoded JSON object, what `map.filter` keeps) keeps its entries side
//! by side too, as they were made, and the tree is made of them when
//! the first change is: once, as the next change starts from it too.
//! What `map.merge` makes of two small maps is made in one go as well,
//! side by side however many entries it has, and so is what the
//! operations on two small sets make. A set is kept in the same three
//! ways.
//!
//! How a map and a set are stored is this file's own. The rest of silt
//! has their sizes, their lookups, their entries and members in order
//! ([`Map::iter`], [`Set::iter`]) and the updates of the stdlib
//! ([`Map::insert`], [`Set::union`], ...), and nothing that tells one
//! way of storing them from another.

use std::cmp::Ordering;
use std::iter::Peekable;
use std::sync::{Arc, OnceLock};

use imbl::OrdMap;
use imbl::shared_ptr::DefaultSharedPtr;

use super::Value;
use super::deep::Kept;

/// The most entries a map, or members a set, keeps side by side; a
/// larger one keeps them in a tree. One made from a tree goes back to
/// side by side only when it has half as many, so that a map that
/// grows and shrinks around the size does not cross it each time.
///
/// A change to a map kept side by side copies its entries: at most
/// this many, a cost that does not grow with the map.
///
/// Measured 2026-10-17 through the VM (one release build with 8, 16
/// and 32, interleaved with main, median of three): map and set
/// literals of 5 and 20 entries, `map.get`, `map.set` and `set.insert`
/// on maps and sets of 5 to 20, JSON objects of 5 and 20 keys, and
/// maps of 1,000 built by `map.set` took the same time with each,
/// within the run's spread of 9%. Memory decided (peak RSS per map of
/// 100,000 built by `map.set`): with 8 or 16 a map of 20 entries is a
/// tree and takes 3,745 or 3,827 B, more than the 3,792 B a std
/// BTreeMap took; with 32 it takes 1,696 B, and one of 32 2,656 B.
pub(super) const FLAT_MOST: usize = 32;

/// A map: its entries, each a key and its value, in the order of the
/// keys.
pub(crate) type Map = Sorted<(Value, Value)>;

/// A set: its members, in their order.
pub(crate) type Set = Sorted<Value>;

/// What a map or a set keeps in the order of its keys: an entry of a
/// map, a key and its value, or a member of a set, which is its own key.
pub trait Keyed: Clone + 'static {
    /// What a tree keeps beside the key: the value of an entry; nothing
    /// beside a member.
    type Beside: Clone + 'static;
    /// What [`Sorted::iter`] hands out of each: an entry's key and value,
    /// a member.
    type Shown<'a>;
    /// Whether one given for a key that is there takes the place of the
    /// one there: an entry does, with its value; a set keeps the member
    /// it has.
    const REPLACES: bool;
    fn key(&self) -> &Value;
    fn beside(&self) -> &Self::Beside;
    fn set_beside(&mut self, beside: Self::Beside);
    fn split(self) -> (Value, Self::Beside);
    fn join(key: Value, beside: Self::Beside) -> Self;
    fn shown<'a>(key: &'a Value, beside: &'a Self::Beside) -> Self::Shown<'a>;
}

impl Keyed for (Value, Value) {
    type Beside = Value;
    type Shown<'a> = (&'a Value, &'a Value);
    const REPLACES: bool = true;

    #[inline]
    fn key(&self) -> &Value {
        &self.0
    }

    #[inline]
    fn beside(&self) -> &Value {
        &self.1
    }

    fn set_beside(&mut self, value: Value) {
        self.1 = value;
    }

    #[inline]
    fn split(self) -> (Value, Value) {
        self
    }

    #[inline]
    fn join(key: Value, value: Value) -> (Value, Value) {
        (key, value)
    }

    #[inline]
    fn shown<'a>(key: &'a Value, value: &'a Value) -> (&'a Value, &'a Value) {
        (key, value)
    }
}

impl Keyed for Value {
    type Beside = ();
    type Shown<'a> = &'a Value;
    const REPLACES: bool = false;

    #[inline]
    fn key(&self) -> &Value {
        self
    }

    #[inline]
    fn beside(&self) -> &() {
        &()
    }

    fn set_beside(&mut self, (): ()) {}

    #[inline]
    fn split(self) -> (Value, ()) {
        (self, ())
    }

    #[inline]
    fn join(member: Value, (): ()) -> Value {
        member
    }

    #[inline]
    fn shown<'a>(member: &'a Value, _: &'a ()) -> &'a Value {
        member
    }
}

/// A map or a set: what it keeps, in the order of the keys.
pub struct Sorted<E: Keyed>(Arc<Kept<Stored<E>>>);

/// The entries of a map, or the members of a set, as they are kept.
pub(crate) enum Stored<E: Keyed> {
    /// Side by side, in key order: at most [`FLAT_MOST`].
    Flat(Box<[E]>),
    /// Side by side, in key order, more than [`FLAT_MOST`]: made in one
    /// go, or of two small ones; and the tree its first change made of
    /// them.
    Side {
        items: Box<[E]>,
        tree: OnceLock<OrdMap<Value, E::Beside>>,
    },
    /// In a tree: more than half of [`FLAT_MOST`].
    Tree(OrdMap<Value, E::Beside>),
}

impl<E: Keyed> Default for Stored<E> {
    fn default() -> Stored<E> {
        Stored::Flat(Box::default())
    }
}

impl<E: Keyed> Clone for Sorted<E> {
    fn clone(&self) -> Sorted<E> {
        Sorted(Arc::clone(&self.0))
    }
}

impl<E: Keyed> Default for Sorted<E> {
    fn default() -> Sorted<E> {
        Sorted(Arc::default())
    }
}

/// Where the item of `key` is among `items`, or where it would go.
#[inline]
fn find<E: Keyed>(items: &[E], key: &Value) -> Result<usize, usize> {
    items.binary_search_by(|item| item.key().cmp(key))
}

/// `items` with `item` at `at`, side by side.
fn with_at<T: Clone>(items: &[T], at: usize, item: T) -> Vec<T> {
    let mut made = Vec::with_capacity(items.len() + 1);
    made.extend_from_slice(&items[..at]);
    made.push(item);
    made.extend_from_slice(&items[at..]);
    copied(made.len());
    made
}

/// `items` without the one at `at`, side by side.
fn without_at<T: Clone>(items: &[T], at: usize) -> Vec<T> {
    let mut made = Vec::with_capacity(items.len() - 1);
    made.extend_from_slice(&items[..at]);
    made.extend_from_slice(&items[at + 1..]);
    copied(made.len());
    made
}

impl<E: Keyed> Sorted<E> {
    /// Whether the two are one: they share what they keep.
    pub fn shares(&self, other: &Sorted<E>) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The map of no entries, or the set of no members.
    pub fn new() -> Sorted<E> {
        Sorted::default()
    }

    fn of(kept: Stored<E>) -> Sorted<E> {
        Sorted(Arc::new(Kept::from(kept)))
    }

    /// Of `items`, which are in key order, each key once, made in one
    /// go.
    fn of_sorted(items: Vec<E>) -> Sorted<E> {
        copied(items.len());
        let items = items.into_boxed_slice();
        match items.len() <= FLAT_MOST {
            true => Sorted::of(Stored::Flat(items)),
            false => Sorted::of(Stored::Side {
                items,
                tree: OnceLock::new(),
            }),
        }
    }

    /// Of `items`, in any order: of a key given twice, a map keeps
    /// the entry given last, a set the member given first, as inserting
    /// them in turn would.
    fn of_unsorted(mut items: Vec<E>) -> Sorted<E> {
        // (A stable sort keeps the items of one key in the order they
        // were given.)
        items.sort_by(|a, b| a.key().cmp(b.key()));
        items.dedup_by(|later, earlier| match later.key().cmp(earlier.key()) {
            Ordering::Equal => {
                if E::REPLACES {
                    std::mem::swap(later, earlier);
                }
                true
            }
            _ => false,
        });
        Sorted::of_sorted(items)
    }

    /// Of the items of `tree`, kept side by side if it has shrunk to
    /// half of [`FLAT_MOST`].
    fn of_tree(tree: OrdMap<Value, E::Beside>) -> Sorted<E> {
        if tree.len() > FLAT_MOST / 2 {
            return Sorted::of(Stored::Tree(tree));
        }
        copied(tree.len());
        let items = tree
            .iter()
            .map(|(key, beside)| E::join(key.clone(), beside.clone()));
        Sorted::of(Stored::Flat(items.collect()))
    }

    fn kept(&self) -> &Stored<E> {
        &self.0
    }

    /// The items, if they are kept side by side.
    fn side(&self) -> Option<&[E]> {
        match self.kept() {
            Stored::Flat(items) | Stored::Side { items, .. } => Some(items),
            Stored::Tree(_) => None,
        }
    }

    /// The tree of one that is not small: the one it keeps its items in,
    /// or, for one made in one go, the one made of them at its first
    /// change.
    fn tree(&self) -> Option<&OrdMap<Value, E::Beside>> {
        match self.kept() {
            Stored::Flat(_) => None,
            Stored::Side { items, tree } => Some(tree.get_or_init(|| {
                copied(items.len());
                items.iter().cloned().map(E::split).collect()
            })),
            Stored::Tree(tree) => Some(tree),
        }
    }

    pub fn len(&self) -> usize {
        match self.side() {
            Some(items) => items.len(),
            None => self.tree().map_or(0, OrdMap::len),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What is kept beside `key`: the value of a map's key.
    pub fn get(&self, key: &Value) -> Option<&E::Beside> {
        match self.side() {
            Some(items) => find(items, key).ok().map(|at| items[at].beside()),
            None => self.tree().and_then(|tree| tree.get(key)),
        }
    }

    /// The entries, each a key and its value, in the order of the keys;
    /// the members in order.
    pub fn iter(&self) -> Items<'_, E> {
        Items(match self.kept() {
            Stored::Flat(items) | Stored::Side { items, .. } => ItemsOf::Flat(items.iter()),
            Stored::Tree(tree) => ItemsOf::Tree(tree.iter()),
        })
    }

    /// The first in the order of the keys, in a number of steps that
    /// grows with the logarithm of how many there are.
    pub(crate) fn first(&self) -> Option<E::Shown<'_>> {
        self.iter().next()
    }

    /// The last in the order of the keys, as [`Sorted::first`].
    pub(crate) fn last(&self) -> Option<E::Shown<'_>> {
        match self.kept() {
            Stored::Flat(items) | Stored::Side { items, .. } => {
                items.last().map(|item| E::shown(item.key(), item.beside()))
            }
            Stored::Tree(tree) => tree.get_max().map(|(key, beside)| E::shown(key, beside)),
        }
    }

    /// Whether this is the one holder of what it keeps, and that is in a
    /// tree: given away, it is changed in place (`Map::put`,
    /// `Set::put`), where a change of one that is held elsewhere too
    /// copies the path of the tree to the key.
    pub(crate) fn held_alone_in_tree(&self) -> bool {
        Arc::strong_count(&self.0) == 1 && matches!(self.kept(), Stored::Tree(_))
    }

    /// With `item`: of a key it has, a map's entry takes the item's
    /// value and a set keeps its member.
    fn with(&self, item: E) -> Sorted<E> {
        match self.kept() {
            Stored::Flat(items) => match find(items, item.key()) {
                Ok(at) if E::REPLACES => {
                    let mut made = items.to_vec();
                    copied(made.len());
                    made[at].set_beside(item.split().1);
                    Sorted::of(Stored::Flat(made.into_boxed_slice()))
                }
                Ok(_) => self.clone(),
                Err(at) if items.len() < FLAT_MOST => {
                    Sorted::of(Stored::Flat(with_at(items, at, item).into_boxed_slice()))
                }
                Err(_) => {
                    copied(items.len() + 1);
                    let mut tree: OrdMap<Value, E::Beside> =
                        items.iter().cloned().map(E::split).collect();
                    let (key, beside) = item.split();
                    tree.insert(key, beside);
                    Sorted::of(Stored::Tree(tree))
                }
            },
            Stored::Side { .. } | Stored::Tree(_) => {
                if !E::REPLACES && self.get(item.key()).is_some() {
                    return self.clone();
                }
                if let Stored::Tree(_) = self.kept() {
                    shared_change();
                }
                let mut tree = self.tree().cloned().unwrap_or_default();
                copied(1);
                let (key, beside) = item.split();
                tree.insert(key, beside);
                Sorted::of(Stored::Tree(tree))
            }
        }
    }

    /// [`Sorted::with`] of one given away: when it is the one holder of
    /// what it keeps, that is changed where it is, for nothing else
    /// has it to see the change. Else it is left as it is and the change
    /// is a new one. (`map.update`, `map.set` and `set.insert` change
    /// so the map or set a fold hands from step to step: each change
    /// copied the path of the tree to the key, a hundred entries and
    /// more.)
    fn put_item(mut self, item: E) -> Sorted<E> {
        let Some(kept) = Arc::get_mut(&mut self.0) else {
            return self.with(item);
        };
        match &mut **kept {
            // (A member it has stays, as `with` keeps it.)
            Stored::Tree(tree) => {
                if E::REPLACES || !tree.contains_key(item.key()) {
                    copied(1);
                    let (key, beside) = item.split();
                    tree.insert(key, beside);
                }
                self
            }
            Stored::Flat(items) if E::REPLACES => match find(items, item.key()) {
                Ok(at) => {
                    copied(1);
                    items[at].set_beside(item.split().1);
                    self
                }
                Err(_) => self.with(item),
            },
            Stored::Flat(_) | Stored::Side { .. } => self.with(item),
        }
    }

    /// Without `key`.
    pub fn remove(&self, key: &Value) -> Sorted<E> {
        match self.kept() {
            Stored::Flat(items) => match find(items, key) {
                Ok(at) => Sorted::of(Stored::Flat(without_at(items, at).into_boxed_slice())),
                Err(_) => self.clone(),
            },
            Stored::Side { .. } | Stored::Tree(_) => match self.get(key).is_some() {
                true => {
                    let mut tree = self.tree().cloned().unwrap_or_default();
                    copied(1);
                    tree.remove(key);
                    Sorted::of_tree(tree)
                }
                false => self.clone(),
            },
        }
    }
}

impl Map {
    /// The map of a literal: `items` are its keys and values, each key
    /// before its value; of a key given twice, the value given last.
    /// (Read in place: built through an iterator that moves each pair,
    /// a loop of map literals took 15% longer.)
    pub(crate) fn of_literal(items: &[Value]) -> Map {
        let (pairs, _) = items.as_chunks::<2>();
        let entries = pairs
            .iter()
            .map(|[key, value]| (key.clone(), value.clone()));
        Map::of_unsorted(entries.collect())
    }

    pub fn contains_key(&self, key: &Value) -> bool {
        self.get(key).is_some()
    }

    /// The keys in order.
    pub fn keys(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(key, _)| key)
    }

    /// The values, in the order of their keys.
    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(_, value)| value)
    }

    /// The map with `key` of the value `value`, whether it had the key
    /// or not.
    pub fn insert(&self, key: Value, value: Value) -> Map {
        self.with((key, value))
    }

    /// `Map::insert` of a map given away ([`Sorted::put_item`]).
    pub(crate) fn put(self, key: Value, value: Value) -> Map {
        self.put_item((key, value))
    }

    /// The entries of the map and those of `other`: of a key both have,
    /// the value `other` has.
    ///
    /// The entries of the smaller map go into the larger one: the cost
    /// grows with the smaller one's size times the logarithm of the
    /// larger one's.
    pub fn merge(&self, other: &Map) -> Map {
        if other.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let (larger, smaller, smaller_wins) = match self.len() >= other.len() {
            true => (self, other, true),
            false => (other, self, false),
        };
        let Some(tree) = larger.tree() else {
            // Both are small: side by side, each key once.
            let mut made = Vec::with_capacity(self.len() + other.len());
            side_by_side(
                self.iter(),
                other.iter(),
                |(key, _)| key,
                |ours, theirs| {
                    let (key, value) = match (ours, theirs) {
                        (Some((key, _)), Some((_, value))) => (key, value),
                        (Some(entry), None) | (None, Some(entry)) => entry,
                        (None, None) => return,
                    };
                    made.push((key.clone(), value.clone()));
                },
            );
            return Map::of_sorted(made);
        };
        let mut tree = tree.clone();
        for (key, value) in smaller.iter() {
            if smaller_wins || !tree.contains_key(key) {
                copied(1);
                tree.insert(key.clone(), value.clone());
            }
        }
        Map::of(Stored::Tree(tree))
    }
}

impl Set {
    pub fn contains(&self, value: &Value) -> bool {
        self.get(value).is_some()
    }

    /// The set with `value` a member, whether it was or not.
    pub fn insert(&self, value: Value) -> Set {
        self.with(value)
    }

    /// `Set::insert` of a set given away ([`Sorted::put_item`]).
    pub(crate) fn put(self, value: Value) -> Set {
        self.put_item(value)
    }

    /// The set and `other`, the larger first.
    fn by_size<'a>(&'a self, other: &'a Set) -> (&'a Set, &'a Set) {
        match self.len() >= other.len() {
            true => (self, other),
            false => (other, self),
        }
    }

    /// The members of either set.
    ///
    /// The members of the smaller set go into the larger one: the cost
    /// grows with the smaller one's size times the logarithm of the
    /// larger one's.
    pub fn union(&self, other: &Set) -> Set {
        let (larger, smaller) = self.by_size(other);
        if smaller.is_empty() {
            return larger.clone();
        }
        let Some(tree) = larger.tree() else {
            // Both are small: side by side, each member once.
            let mut made = Vec::with_capacity(self.len() + other.len());
            side_by_side(
                self.iter(),
                other.iter(),
                |member| member,
                |ours, theirs| {
                    if let Some(member) = ours.or(theirs) {
                        made.push(member.clone());
                    }
                },
            );
            return Set::of_sorted(made);
        };
        let mut made: Option<OrdMap<Value, ()>> = None;
        for member in smaller.iter() {
            if !tree.contains_key(member) {
                copied(1);
                made.get_or_insert_with(|| tree.clone())
                    .insert(member.clone(), ());
            }
        }
        match made {
            Some(tree) => Set::of(Stored::Tree(tree)),
            None => larger.clone(),
        }
    }

    /// The members of both sets.
    ///
    /// The smaller set is walked and each of its members looked up in
    /// the larger one.
    pub fn intersection(&self, other: &Set) -> Set {
        let (larger, smaller) = self.by_size(other);
        let both = smaller.iter().filter(|member| larger.contains(member));
        Set::of_sorted(both.cloned().collect())
    }

    /// The members of the set that `other` does not have.
    ///
    /// The smaller set is walked: the members of the set that `other`
    /// lacks are kept, or those of `other` are taken out of the set.
    pub fn difference(&self, other: &Set) -> Set {
        let tree = match self.tree() {
            Some(tree) if self.len() > other.len() => tree,
            _ => {
                let kept = self.iter().filter(|member| !other.contains(member));
                let kept: Vec<Value> = kept.cloned().collect();
                return match kept.len() == self.len() {
                    true => self.clone(),
                    false => Set::of_sorted(kept),
                };
            }
        };
        let mut made: Option<OrdMap<Value, ()>> = None;
        for member in other.iter() {
            if tree.contains_key(member) {
                copied(1);
                made.get_or_insert_with(|| tree.clone()).remove(member);
            }
        }
        match made {
            Some(tree) => Set::of_tree(tree),
            None => self.clone(),
        }
    }

    /// The members of one of the sets and not of the other.
    ///
    /// Each member of the smaller set goes into the larger one, or out
    /// of it if it has it.
    pub fn symmetric_difference(&self, other: &Set) -> Set {
        let (larger, smaller) = self.by_size(other);
        if smaller.is_empty() {
            return larger.clone();
        }
        let Some(tree) = larger.tree() else {
            // Both are small: side by side.
            let mut made = Vec::with_capacity(self.len() + other.len());
            side_by_side(
                self.iter(),
                other.iter(),
                |member| member,
                |ours, theirs| {
                    if let (Some(member), None) | (None, Some(member)) = (ours, theirs) {
                        made.push(member.clone());
                    }
                },
            );
            return Set::of_sorted(made);
        };
        let mut tree = tree.clone();
        for member in smaller.iter() {
            copied(1);
            if tree.remove(member).is_none() {
                tree.insert(member.clone(), ());
            }
        }
        Set::of_tree(tree)
    }

    /// Whether `other` has every member of the set.
    pub fn is_subset(&self, other: &Set) -> bool {
        self.len() <= other.len() && self.iter().all(|member| other.contains(member))
    }
}

/// Walk two sequences in the order of `key` side by side, each with no
/// key twice: `each` gets an item of the first with the item of the
/// second of its key, if any, and an item of either that the other has
/// no item of the key of, in the order of the keys.
fn side_by_side<A, I, J>(
    first: I,
    second: J,
    key: impl Fn(&A) -> &Value,
    mut each: impl FnMut(Option<A>, Option<A>),
) where
    I: Iterator<Item = A>,
    J: Iterator<Item = A>,
{
    let (mut first, mut second): (Peekable<I>, Peekable<J>) = (first.peekable(), second.peekable());
    loop {
        let order = match (first.peek(), second.peek()) {
            (Some(a), Some(b)) => key(a).cmp(key(b)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => return,
        };
        match order {
            Ordering::Less => each(first.next(), None),
            Ordering::Greater => each(None, second.next()),
            Ordering::Equal => each(first.next(), second.next()),
        }
    }
}

/// Of the items: of a key given twice, a map's entry given last, a set's
/// member given first ([`Sorted::of_unsorted`]).
impl<E: Keyed> FromIterator<E> for Sorted<E> {
    fn from_iter<I: IntoIterator<Item = E>>(items: I) -> Sorted<E> {
        Sorted::of_unsorted(items.into_iter().collect())
    }
}

/// The entries of a map in the order of their keys, the members of a
/// set in order ([`Sorted::iter`]).
pub struct Items<'a, E: Keyed>(ItemsOf<'a, E>);

enum ItemsOf<'a, E: Keyed> {
    Flat(std::slice::Iter<'a, E>),
    Tree(imbl::ordmap::Iter<'a, Value, E::Beside, DefaultSharedPtr>),
}

impl<'a, E: Keyed> Iterator for Items<'a, E> {
    type Item = E::Shown<'a>;

    #[inline]
    fn next(&mut self) -> Option<E::Shown<'a>> {
        match &mut self.0 {
            ItemsOf::Flat(items) => items.next().map(|item| E::shown(item.key(), item.beside())),
            ItemsOf::Tree(items) => items.next().map(|(key, beside)| E::shown(key, beside)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.0 {
            ItemsOf::Flat(items) => items.size_hint(),
            ItemsOf::Tree(items) => items.size_hint(),
        }
    }
}

impl<E: Keyed> ExactSizeIterator for Items<'_, E> {}

/// The entries of a map in the order of their keys, the members of a
/// set in order, for as long as the iterator is kept: of one kept side
/// by side, each in turn; of one kept in a tree, the parts of the tree
/// in turn, each copied when the iterator comes to it. Nothing is
/// copied when the iterator is made.
pub struct IntoItems<E: Keyed>(IntoItemsOf<E>);

enum IntoItemsOf<E: Keyed> {
    Flat { of: Sorted<E>, at: usize },
    Tree(imbl::ordmap::ConsumingIter<Value, E::Beside, DefaultSharedPtr>),
}

impl<E: Keyed> Iterator for IntoItems<E> {
    type Item = E;

    fn next(&mut self) -> Option<E> {
        match &mut self.0 {
            IntoItemsOf::Flat { of, at } => {
                let item = of.side()?.get(*at)?.clone();
                *at += 1;
                Some(item)
            }
            IntoItemsOf::Tree(items) => items.next().map(|(key, beside)| E::join(key, beside)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.0 {
            IntoItemsOf::Flat { of, at } => {
                let left = of.len() - at;
                (left, Some(left))
            }
            IntoItemsOf::Tree(items) => items.size_hint(),
        }
    }
}

impl<E: Keyed> IntoIterator for Sorted<E> {
    type Item = E;
    type IntoIter = IntoItems<E>;

    fn into_iter(self) -> IntoItems<E> {
        IntoItems(match self.kept() {
            Stored::Tree(tree) => IntoItemsOf::Tree(tree.clone().into_iter()),
            _ => IntoItemsOf::Flat { of: self, at: 0 },
        })
    }
}

/// Count a change of a map or a set in a tree that another holder
/// shares: it copies the tree's path to the key.
#[inline]
fn shared_change() {
    #[cfg(test)]
    shares::SHARED.set(shares::SHARED.get() + 1);
}

/// How many changes of maps and sets found them in a tree held
/// elsewhere too: each copied the path of the tree to the key. What
/// the tests of folds and functions that hand a map or a set on count.
#[cfg(test)]
pub(super) mod shares {
    use std::cell::Cell;

    thread_local! {
        pub(super) static SHARED: Cell<u64> = const { Cell::new(0) };
    }

    /// The changes of shared maps and sets on this thread so far.
    pub(crate) fn count() -> u64 {
        SHARED.get()
    }
}

/// Count `n` entries, or members, copied or moved into storage made
/// for a map or a set.
#[inline]
fn copied(n: usize) {
    #[cfg(any(test, feature = "test-hooks"))]
    copies::COPIED.set(copies::COPIED.get() + n as u64);
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = n;
}

/// How many entries and members have been copied, or moved, into
/// storage made for maps and sets: what the tests of how the cost of a
/// change grows with the size count. An entry more put into a tree, or
/// one taken out of it, is one; entries side by side, or a tree, made
/// of entries are as many as they hold. (A tree copies part of the
/// path from its root to the entry it changes, at most 16 entries a
/// level, which is not counted here.)
#[cfg(any(test, feature = "test-hooks"))]
pub mod copies {
    use std::cell::Cell;

    thread_local! {
        pub(super) static COPIED: Cell<u64> = const { Cell::new(0) };
    }

    /// The entries and members copied, or moved, into storage for maps
    /// and sets on this thread so far.
    pub fn count() -> u64 {
        COPIED.get()
    }
}

#[cfg(test)]
impl<E: Keyed> Sorted<E> {
    /// Of `items`, in key order, each key once, kept as `kind` says
    /// however many there are: `"flat"`, `"side"` (as one made in one go) or
    /// `"tree"`.
    pub(super) fn stored(items: Vec<E>, kind: &str) -> Sorted<E> {
        match kind {
            "flat" => Sorted::of(Stored::Flat(items.into_boxed_slice())),
            "side" => Sorted::of(Stored::Side {
                items: items.into_boxed_slice(),
                tree: OnceLock::new(),
            }),
            _ => Sorted::of(Stored::Tree(items.into_iter().map(E::split).collect())),
        }
    }

    /// How it keeps its items: `"flat"`, `"side"` or `"tree"`.
    pub(super) fn kept_as(&self) -> &'static str {
        match self.kept() {
            Stored::Flat(_) => "flat",
            Stored::Side { .. } => "side",
            Stored::Tree(_) => "tree",
        }
    }
}
