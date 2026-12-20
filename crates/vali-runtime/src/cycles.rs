//! Trial deletion (Bacon and Rajan, "Concurrent Cycle Collection in
//! Reference Counted Systems", synchronous form; ADR 0003): what counting
//! alone never frees, a cycle of objects that refer only to each other.
//!
//! An object whose count drops but stays above zero may have just lost its
//! last reference from outside a cycle, so it is buffered as a candidate.
//! Collecting takes the candidates and subtracts the references inside the
//! graph they reach (marking it gray); what still has a count is referred to
//! from outside, so its references are added back (black), and the rest
//! (white) is garbage.
//!
//! Every walk keeps its own work list instead of recursing, so a long list
//! cannot overflow the stack. Counts here are exact while the walk runs:
//! a strategy that defers the stack's references counts them in first.

use vali_abi::{Header, Tag, TypeCode};

use crate::value::Value;

/// What an object is to the collector while it runs. Between collections,
/// every object is black, or purple while it is a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Colour {
    /// In use, or not yet looked at.
    Black = 0,
    /// Possibly garbage: the collector is subtracting its inner references.
    Gray = 1,
    /// Garbage.
    White = 2,
    /// A candidate: its count dropped, but not to zero.
    Purple = 3,
}

impl Colour {
    pub(crate) fn from_bits(bits: u32) -> Self {
        match bits & 3 {
            0 => Colour::Black,
            1 => Colour::Gray,
            2 => Colour::White,
            _ => Colour::Purple,
        }
    }
}

/// `v`'s size in words, with the objects it refers to pushed onto the list:
/// the runtime's description of its objects.
pub(crate) type Describe = unsafe fn(Value, &mut Vec<Value>) -> usize;

/// How a counting strategy keeps an object's count, colour and buffered
/// flag.
pub(crate) trait Counted {
    /// The strategy's heap.
    type Heap;

    fn count(v: Value) -> usize;
    /// Whether `v`'s count is sticky: nothing counts it, so it is never
    /// freed. A pool object always is; so is a heap object whose count
    /// reached its maximum.
    fn stuck(v: Value) -> bool;
    /// Counts `v` up, as a reference is restored.
    fn increment(v: Value);
    /// Counts `v` down, as a reference inside a candidate graph is
    /// subtracted: never to below zero, and never buffering.
    fn decrement(v: Value);
    fn colour(v: Value) -> Colour;
    fn set_colour(v: Value, colour: Colour);
    fn buffered(v: Value) -> bool;
    fn set_buffered(v: Value, on: bool);
    /// Returns `v`'s memory, of `words` words, to the heap.
    ///
    /// # Safety
    ///
    /// Nothing may refer to `v`, and nothing may use it afterwards.
    unsafe fn reclaim(heap: &mut Self::Heap, v: Value, words: usize);
}

/// Whether an object of `v`'s type can be part of a cycle: whether it can
/// refer to an object that can refer back. Strings, symbols, numbers and
/// bytevectors refer only to bytes, so they are never candidates (the
/// Recycler's "green" objects).
pub(crate) fn may_cycle(v: Value) -> bool {
    match v.tag() {
        Tag::Pair | Tag::Closure => true,
        Tag::Other => {
            // SAFETY: an "other" object is live and starts with its header.
            let header = Header(unsafe { *(v.address() as *const u64) });
            matches!(
                header.type_code(),
                Some(
                    TypeCode::Vector
                        | TypeCode::Record
                        | TypeCode::Box
                        | TypeCode::RecordType
                        | TypeCode::Ipair
                        | TypeCode::Continuation
                        | TypeCode::Code
                )
            )
        }
        _ => false,
    }
}

/// How many entries of `Cycles::garbage` keep their memory between
/// collections: 64 KiB of it. The work lists keep as much.
const GARBAGE_KEPT: usize = 4096;

/// The candidate buffer and the collector's work lists.
#[derive(Debug, Default)]
pub(crate) struct Cycles {
    candidates: Vec<Value>,
    work: Vec<Value>,
    black: Vec<Value>,
    children: Vec<Value>,
    /// What a collection found to be garbage, with each object's size in
    /// words, to free once nothing more is looked at.
    garbage: Vec<(Value, usize)>,
}

impl Cycles {
    /// How many candidates wait.
    pub(crate) fn candidates(&self) -> usize {
        self.candidates.len()
    }

    /// `v`'s count dropped but not to zero: it may be all that keeps a
    /// cycle alive, so it waits for the next collection, purple.
    #[inline]
    pub(crate) fn possible_root<C: Counted>(&mut self, v: Value) {
        if !may_cycle(v) {
            return;
        }
        C::set_colour(v, Colour::Purple);
        if !C::buffered(v) {
            C::set_buffered(v, true);
            self.candidates.push(v);
        }
    }

    /// Frees the candidates from the `from`th on that counting freed while
    /// they waited, found black with a count of zero, so the garbage an
    /// epoch makes is not kept until the next collection.
    ///
    /// # Safety
    ///
    /// Nothing may refer to an object counting freed.
    pub(crate) unsafe fn sweep<C: Counted>(
        &mut self,
        heap: &mut C::Heap,
        from: usize,
        describe: Describe,
    ) {
        let mut kept = from;
        for i in from..self.candidates.len() {
            let v = self.candidates[i];
            if C::colour(v) == Colour::Black && C::count(v) == 0 {
                C::set_buffered(v, false);
                // SAFETY: passed on to the caller, and the buffer no longer
                // refers to `v`.
                unsafe {
                    let words = describe(v, &mut self.children);
                    self.children.clear();
                    C::reclaim(heap, v, words);
                }
            } else {
                self.candidates[kept] = v;
                kept += 1;
            }
        }
        self.candidates.truncate(kept);
        // A large object freed here grew `children` (#88).
        self.shrink_work_lists();
    }

    /// Frees every cycle of garbage the candidates reach.
    ///
    /// # Safety
    ///
    /// Every count must be exact: each reference to an object from the
    /// heap, the runtime and the stack counted once. An object counting
    /// freed while buffered must have been left black, with a count of zero,
    /// for this to free.
    ///
    /// `finalize` is called with each object the collection frees, before
    /// its memory goes; those counting freed earlier were finalized then.
    pub(crate) unsafe fn collect<C: Counted>(
        &mut self,
        heap: &mut C::Heap,
        describe: Describe,
        finalize: &mut dyn FnMut(Value),
    ) {
        let mut roots = std::mem::take(&mut self.candidates);
        // Mark the roots: subtract the references inside what each reaches.
        roots.retain(|&s| {
            if C::colour(s) == Colour::Purple {
                // SAFETY: a candidate is live.
                unsafe { self.mark_gray::<C>(s, describe) };
                return true;
            }
            C::set_buffered(s, false);
            if C::colour(s) == Colour::Black && C::count(s) == 0 {
                // Counting freed it while it waited here.
                // SAFETY: nothing refers to it, and the buffer no longer
                // does.
                unsafe {
                    let words = describe(s, &mut self.children);
                    self.children.clear();
                    C::reclaim(heap, s, words);
                }
            }
            false
        });
        for &s in &roots {
            // SAFETY: the roots and what they reach are live.
            unsafe { self.scan::<C>(s, describe) };
        }
        for &s in &roots {
            C::set_buffered(s, false);
            // SAFETY: the roots and what they reach are still there, as
            // nothing white is freed until the walks are done.
            unsafe { self.collect_white::<C>(s, describe, finalize) };
        }
        for (v, words) in self.garbage.drain(..) {
            // SAFETY: only garbage refers to it, none of which is looked at
            // again, and the buffer no longer does. It is here once.
            unsafe { C::reclaim(heap, v, words) };
        }
        // Ordinary collections reuse their memory, but one that looked at
        // much more does not hold on to it (#86, #88).
        self.garbage.shrink_to(GARBAGE_KEPT);
        self.shrink_work_lists();
        roots.clear();
        // Keep the buffer's memory for the next round.
        if self.candidates.is_empty() {
            self.candidates = roots;
        }
    }

    /// Gives back what the work lists took beyond 64 KiB each, while no
    /// walk holds them. A `Value` is half the size of a `garbage` entry.
    fn shrink_work_lists(&mut self) {
        for list in [&mut self.work, &mut self.black, &mut self.children] {
            list.shrink_to(2 * GARBAGE_KEPT);
        }
    }

    /// Colours what `s` reaches gray, subtracting each reference among it.
    unsafe fn mark_gray<C: Counted>(&mut self, s: Value, describe: Describe) {
        if C::colour(s) == Colour::Gray {
            return;
        }
        C::set_colour(s, Colour::Gray);
        self.work.push(s);
        while let Some(x) = self.work.pop() {
            // SAFETY: what a live object refers to is live.
            unsafe { describe(x, &mut self.children) };
            for t in self.children.drain(..) {
                // A child with a stuck count is a leaf: never freed, it
                // keeps alive what it reaches, so its references are never
                // subtracted, and neither its count nor its colour changes.
                if C::stuck(t) {
                    continue;
                }
                C::decrement(t);
                if C::colour(t) != Colour::Gray {
                    C::set_colour(t, Colour::Gray);
                    self.work.push(t);
                }
            }
        }
    }

    /// Sorts the gray graph from `s`: what still has a count is referred to
    /// from outside, and so is all it reaches; the rest is white.
    unsafe fn scan<C: Counted>(&mut self, s: Value, describe: Describe) {
        self.work.push(s);
        while let Some(x) = self.work.pop() {
            if C::colour(x) != Colour::Gray {
                continue;
            }
            if C::count(x) > 0 {
                // SAFETY: as above.
                unsafe { self.scan_black::<C>(x, describe) };
            } else {
                C::set_colour(x, Colour::White);
                // SAFETY: as above.
                unsafe { describe(x, &mut self.work) };
            }
        }
    }

    /// Colours what `s` reaches black, restoring each reference among it.
    unsafe fn scan_black<C: Counted>(&mut self, s: Value, describe: Describe) {
        C::set_colour(s, Colour::Black);
        self.black.push(s);
        while let Some(x) = self.black.pop() {
            // SAFETY: as above.
            unsafe { describe(x, &mut self.children) };
            for t in self.children.drain(..) {
                if C::stuck(t) {
                    continue;
                }
                C::increment(t);
                if C::colour(t) != Colour::Black {
                    C::set_colour(t, Colour::Black);
                    self.black.push(t);
                }
            }
        }
    }

    /// Gathers the white objects `s` reaches as garbage, finalizing each. A
    /// white candidate still in the buffer is left for its own turn, so
    /// nothing is gathered twice. None is freed yet: garbage looked at
    /// later, from `s` or from another root, may refer to it, and reads its
    /// colour.
    unsafe fn collect_white<C: Counted>(
        &mut self,
        s: Value,
        describe: Describe,
        finalize: &mut dyn FnMut(Value),
    ) {
        if C::colour(s) != Colour::White || C::buffered(s) {
            return;
        }
        C::set_colour(s, Colour::Black);
        self.work.push(s);
        while let Some(x) = self.work.pop() {
            // SAFETY: `x` is garbage, not yet freed: it was coloured black
            // as it was pushed, so it is pushed once.
            unsafe {
                let words = describe(x, &mut self.children);
                for t in self.children.drain(..) {
                    if !C::stuck(t) && C::colour(t) == Colour::White && !C::buffered(t) {
                        C::set_colour(t, Colour::Black);
                        self.work.push(t);
                    }
                }
                finalize(x);
                self.garbage.push((x, words));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// An object of a pretend heap, named by its index, a fixnum.
    struct Node {
        count: usize,
        colour: Colour,
        buffered: bool,
        freed: bool,
        children: Vec<usize>,
    }

    thread_local! {
        static NODES: RefCell<Vec<Node>> = const { RefCell::new(Vec::new()) };
    }

    /// What `f` gives for the object `v`, which must not be freed.
    fn node<T>(v: Value, f: impl FnOnce(&mut Node) -> T) -> T {
        let n = v.as_fixnum().expect("a node") as usize;
        NODES.with_borrow_mut(|nodes| {
            assert!(!nodes[n].freed, "object {n} is used after it is freed");
            f(&mut nodes[n])
        })
    }

    fn value(n: usize) -> Value {
        Value::fixnum(n as i64).expect("small")
    }

    /// Counts the pretend heap's objects, and refuses a freed one.
    struct Checked;

    impl Counted for Checked {
        type Heap = ();

        fn count(v: Value) -> usize {
            node(v, |n| n.count)
        }
        fn stuck(v: Value) -> bool {
            node(v, |_| false)
        }
        fn increment(v: Value) {
            node(v, |n| n.count += 1);
        }
        fn decrement(v: Value) {
            node(v, |n| n.count -= 1);
        }
        fn colour(v: Value) -> Colour {
            node(v, |n| n.colour)
        }
        fn set_colour(v: Value, colour: Colour) {
            node(v, |n| n.colour = colour);
        }
        fn buffered(v: Value) -> bool {
            node(v, |n| n.buffered)
        }
        fn set_buffered(v: Value, on: bool) {
            node(v, |n| n.buffered = on);
        }
        unsafe fn reclaim(_: &mut (), v: Value, _: usize) {
            node(v, |n| n.freed = true);
        }
    }

    unsafe fn describe(v: Value, children: &mut Vec<Value>) -> usize {
        node(v, |n| children.extend(n.children.iter().map(|&c| value(c))));
        1
    }

    /// Collects a heap of objects with these `children`, the `candidates`
    /// buffered and `held` referred to from outside: which are freed.
    fn collect(children: &[&[usize]], candidates: &[usize], held: &[usize]) -> Vec<bool> {
        collect_with(&mut Cycles::default(), children, candidates, held)
    }

    /// As `collect`, with the collector `cycles`.
    fn collect_with(
        cycles: &mut Cycles,
        children: &[&[usize]],
        candidates: &[usize],
        held: &[usize],
    ) -> Vec<bool> {
        let count = |n| {
            let inner = children.iter().copied().flatten().filter(|&&c| c == n);
            inner.count() + held.iter().filter(|&&h| h == n).count()
        };
        let nodes = children.iter().enumerate().map(|(n, children)| Node {
            count: count(n),
            colour: match candidates.contains(&n) {
                true => Colour::Purple,
                false => Colour::Black,
            },
            buffered: candidates.contains(&n),
            freed: false,
            children: children.to_vec(),
        });
        NODES.set(nodes.collect());
        cycles.candidates = candidates.iter().map(|&n| value(n)).collect();
        // SAFETY: the counts are exact, and `Checked` checks the rest.
        unsafe { cycles.collect::<Checked>(&mut (), describe, &mut |_| {}) };
        NODES.with_borrow(|nodes| nodes.iter().map(|n| n.freed).collect())
    }

    /// Garbage that refers to garbage collected before it does not make
    /// the collector look at freed memory (#84).
    #[test]
    fn nothing_freed_is_looked_at() {
        // Within one candidate's cycle.
        assert_eq!(collect(&[&[1], &[0]], &[0], &[]), [true, true]);
        // Through candidates that reach each other.
        assert_eq!(
            collect(&[&[1], &[2], &[0, 1]], &[2, 0, 1], &[]),
            [true, true, true]
        );
        // From a later candidate's garbage to an earlier one's.
        assert_eq!(collect(&[&[0], &[1, 0]], &[0, 1], &[]), [true, true]);
        // What is held from outside stays, with what it reaches.
        assert_eq!(
            collect(&[&[1], &[0], &[2, 0]], &[0, 2], &[0]),
            [false, false, true]
        );
    }

    /// A collection that frees much does not keep the memory its lists
    /// took (#86, #88), though ordinary ones do.
    #[test]
    fn a_large_collection_gives_its_memory_back() {
        let mut cycles = Cycles::default();
        assert_eq!(
            collect_with(&mut cycles, &[&[1], &[0]], &[0], &[]),
            [true, true]
        );
        assert!(cycles.garbage.capacity() > 0);
        // One object that refers to itself and to many others.
        let count = 4 * GARBAGE_KEPT;
        let all: Vec<usize> = (0..count).collect();
        let mut children: Vec<&[usize]> = vec![&[]; count];
        children[0] = &all;
        let freed = collect_with(&mut cycles, &children, &[0], &[]);
        assert!(freed.iter().all(|&f| f));
        assert!(cycles.garbage.capacity() < 2 * GARBAGE_KEPT);
        for list in [&cycles.work, &cycles.black, &cycles.children] {
            assert!(list.capacity() <= 2 * GARBAGE_KEPT, "{}", list.capacity());
        }
        // Held from outside, so the scan colours all of it black again.
        let freed = collect_with(&mut cycles, &children, &[0], &[0]);
        assert!(freed.iter().all(|&f| !f));
        for list in [&cycles.work, &cycles.black, &cycles.children] {
            assert!(list.capacity() <= 2 * GARBAGE_KEPT, "{}", list.capacity());
        }
    }

    /// Sweeping a large object that counting freed does not keep the
    /// memory its description took (#88).
    #[test]
    fn a_large_sweep_gives_its_memory_back() {
        let count = 4 * GARBAGE_KEPT;
        let mut nodes: Vec<Node> = (0..count)
            .map(|_| Node {
                count: 1,
                colour: Colour::Black,
                buffered: false,
                freed: false,
                children: Vec::new(),
            })
            .collect();
        // Counting freed it while it waited, after its count reached zero.
        nodes[0].count = 0;
        nodes[0].buffered = true;
        nodes[0].children = (0..count).collect();
        NODES.set(nodes);
        let mut cycles = Cycles {
            candidates: vec![value(0)],
            ..Cycles::default()
        };
        // SAFETY: nothing refers to object 0, and `Checked` checks the rest.
        unsafe { cycles.sweep::<Checked>(&mut (), 0, describe) };
        assert_eq!(cycles.candidates(), 0);
        assert!(NODES.with_borrow(|nodes| nodes[0].freed));
        assert!(cycles.children.capacity() <= 2 * GARBAGE_KEPT);
    }
}
