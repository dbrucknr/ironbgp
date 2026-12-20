//! [`UnsentIndex`]: the announcements a peer has not been sent yet, and since
//! when (ADR-101).
//!
//! A withdrawal may go to a peer only when nothing that overlaps it has been
//! waiting since the same time or earlier; otherwise addresses that were never
//! without a route lose theirs at the peer. This answers that question: which
//! unsent announcements overlap a prefix and are at least as old as a time.
//!
//! **Inheriting.** A route withdrawn before it was sent leaves its addresses
//! to the routes that overlap it, so those have now waited as long as it had.
//! A route inside it takes its time. The nearest route around it takes the
//! time for that part only (its [`Part`]): were the whole route to count as
//! that old, the time would spread to addresses that have nothing to do with
//! the withdrawn one, and from there on without end. A route keeps one part;
//! a second is merged with it, into the smallest prefix around both with the
//! earlier time. Merging can only make a withdrawal wait for more than it has
//! to, never for less.
//!
//! **Structure.** A path-compressed binary trie, each node with the earliest
//! time of its subtree, so a query goes down the branches that have an answer
//! and no others. Taking a time over a whole subtree is written at its top
//! (`cap`) and passed down when a later change goes that way. Every change
//! costs at most one visit per bit of prefix length; a query, that for each
//! prefix it yields. Nodes are kept in chunks, so growing never moves them
//! (ADR-071).

use std::collections::HashMap;

use ipnetx::interfaces::IpAddress;
use ironbgp_types::Nlri;
use smallvec::SmallVec;

use crate::mutants::{Mutant, active};

/// No time, later than every time.
const NEVER: u64 = u64::MAX;
/// No node.
const NIL: u32 = u32::MAX;
/// Nodes in a chunk.
const CHUNK: usize = 1024;

/// How long an unsent announcement has been waiting. Times are the caller's:
/// any counter that never goes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiting<A: IpAddress> {
    /// Since when the route as a whole has been waiting.
    pub since: u64,
    /// The part of it that has been waiting longer, if one has.
    pub part: Option<Part<A>>,
}

/// A part of an unsent route that stands in for a route inside it, which was
/// withdrawn before it was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part<A: IpAddress> {
    /// The addresses.
    pub prefix: Nlri<A>,
    /// Since when they have been waiting.
    pub since: u64,
}

#[derive(Debug, Clone, Copy)]
struct Node<A: IpAddress> {
    prefix: Nlri<A>,
    /// Whether `parts` has an entry for `prefix`.
    has_part: bool,
    kids: [u32; 2],
    /// Since when `prefix` has been waiting; [`NEVER`] if it is not in the
    /// index and the node only joins its two branches.
    since: u64,
    /// The earliest time in the subtree, this node and parts included.
    low: u64,
    /// A time every node *below* this one is yet to take.
    cap: u64,
}

/// The unsent announcements of one peer and family. See the [module
/// documentation](self).
#[derive(Debug)]
pub struct UnsentIndex<A: IpAddress> {
    root: u32,
    chunks: Vec<Vec<Node<A>>>,
    free: Vec<u32>,
    parts: HashMap<Nlri<A>, Part<A>, ahash::RandomState>,
    len: usize,
    /// The nodes from the root to where a change is made; kept for its
    /// allocation.
    path: Vec<u32>,
    /// Nodes looked at, for the tests of the cost.
    #[cfg(test)]
    visited: std::cell::Cell<usize>,
}

impl<A: IpAddress> Default for UnsentIndex<A> {
    fn default() -> Self {
        Self {
            root: NIL,
            chunks: Vec::new(),
            free: Vec::new(),
            parts: HashMap::default(),
            len: 0,
            path: Vec::new(),
            #[cfg(test)]
            visited: std::cell::Cell::new(0),
        }
    }
}

fn covers<A: IpAddress>(outer: Nlri<A>, inner: Nlri<A>) -> bool {
    outer.prefix().covers(&inner.prefix())
}

/// Bit `at` of `prefix`'s address, counted from the most significant.
fn bit<A: IpAddress>(prefix: Nlri<A>, at: u8) -> usize {
    usize::from((prefix.prefix().ip().to_u128() >> (A::BITS - 1 - at)) & 1 == 1)
}

/// The smallest prefix around both.
fn around<A: IpAddress>(a: Nlri<A>, b: Nlri<A>) -> Nlri<A> {
    let differ = a.prefix().ip().to_u128() ^ b.prefix().ip().to_u128();
    let unused = 128 - u32::from(A::BITS);
    let same = u8::try_from(differ.leading_zeros() - unused).expect("at most 128");
    let len = same.min(a.prefix_len()).min(b.prefix_len());
    Nlri::new(a.prefix().ip(), len)
        .expect("no longer than either")
        .masked()
}

impl<A: IpAddress> UnsentIndex<A> {
    /// An index of nothing. Allocates nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many announcements are waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether none is.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The earliest time anything here has been waiting since, parts included.
    #[must_use]
    pub fn oldest(&self) -> Option<u64> {
        (self.root != NIL).then(|| self.node(self.root).low)
    }

    /// `prefix` is announced and unsent since `since`. If it is here already
    /// it keeps its place: the earlier time, and its part.
    pub fn insert(&mut self, prefix: Nlri<A>, since: u64) {
        debug_assert!(since < NEVER);
        let prefix = prefix.masked();
        let mut at = self.start();
        loop {
            if at == NIL {
                let leaf = self.alloc(prefix, since, [NIL; 2]);
                self.hang(prefix, leaf);
                self.len += 1;
                break;
            }
            let here = self.node(at).prefix;
            if here == prefix {
                self.pass_down(at);
                self.len += usize::from(self.node(at).since == NEVER);
                self.take(at, since);
                self.path.push(at);
                break;
            }
            if covers(here, prefix) {
                at = self.step_down(at, prefix);
                continue;
            }
            let top = around(here, prefix);
            let mut kids = [NIL; 2];
            kids[bit(here, top.prefix_len())] = at;
            let own = if top == prefix {
                since
            } else {
                kids[bit(prefix, top.prefix_len())] = self.alloc(prefix, since, [NIL; 2]);
                NEVER
            };
            let top_node = self.alloc(top, own, kids);
            self.hang(prefix, top_node);
            self.path.push(top_node);
            self.len += 1;
            break;
        }
        self.refresh_path();
    }

    /// `prefix` is not waiting any more: it was sent, or withdrawn. Returns
    /// how long it had been. After a withdrawal the caller has what overlaps
    /// it [`inherit`](Self::inherit) both times, once everything announced
    /// with it is in the index.
    pub fn remove(&mut self, prefix: Nlri<A>) -> Option<Waiting<A>> {
        let prefix = prefix.masked();
        let mut at = self.start();
        loop {
            if at == NIL || !covers(self.node(at).prefix, prefix) {
                return None;
            }
            if self.node(at).prefix == prefix {
                break;
            }
            at = self.step_down(at, prefix);
        }
        let since = self.node(at).since;
        if since == NEVER {
            return None;
        }
        self.pass_down(at);
        self.path.push(at);
        let part = self.node(at).has_part.then(|| self.parts.remove(&prefix));
        let node = self.node_mut(at);
        node.since = NEVER;
        node.has_part = false;
        self.len -= 1;
        self.refresh_path();
        if self.is_empty() {
            // Nothing to keep the room for: a pending load can be large.
            self.chunks.truncate(1);
            self.chunks.iter_mut().for_each(Vec::clear);
            self.free = Vec::new();
            self.parts = HashMap::default();
        }
        Some(Waiting {
            since,
            part: part.flatten(),
        })
    }

    /// A route for `gone` that had been waiting since `since` was withdrawn:
    /// what overlaps it stands in for it.
    pub fn inherit(&mut self, gone: Nlri<A>, since: u64) {
        debug_assert!(since < NEVER);
        let gone = gone.masked();
        let mut at = self.start();
        let mut nearest = None;
        while at != NIL {
            let here = self.node(at).prefix;
            if covers(gone, here) {
                self.lower(at, since);
                break;
            }
            if !covers(here, gone) {
                break;
            }
            if self.node(at).since != NEVER {
                nearest = Some(at);
            }
            at = self.step_down(at, gone);
        }
        if let Some(at) = nearest.filter(|&at| since < self.node(at).since) {
            let outer = self.node(at).prefix;
            let part = match self.part(at) {
                None => Part {
                    prefix: gone,
                    since,
                },
                Some(old) => Part {
                    prefix: around(old.prefix, gone),
                    since: old.since.min(since),
                },
            };
            self.parts.insert(outer, part);
            self.node_mut(at).has_part = true;
        }
        self.refresh_path();
    }

    /// How long `prefix` has been waiting, if it is here.
    #[must_use]
    pub fn get(&self, prefix: Nlri<A>) -> Option<Waiting<A>> {
        let prefix = prefix.masked();
        let (mut at, mut cap) = (self.root, NEVER);
        while at != NIL {
            let node = self.node(at);
            if node.prefix == prefix {
                let since = node.since.min(cap);
                return (node.since != NEVER).then(|| Waiting {
                    since,
                    part: self.part(at).filter(|part| part.since < since),
                });
            }
            if !covers(node.prefix, prefix) {
                return None;
            }
            cap = cap.min(node.cap);
            at = node.kids[bit(prefix, node.prefix.prefix_len())];
        }
        None
    }

    /// The unsent announcements a removal of `prefix` made at `time` has to
    /// wait for: those that overlap it and have been waiting, where they do,
    /// since `time` or before. In address order, a route before those inside
    /// it. Lazy: taking one costs one way down the trie.
    pub fn blocking(&self, prefix: Nlri<A>, time: u64) -> Blocking<'_, A> {
        let mut stack = SmallVec::new();
        if self.root != NIL {
            stack.push((self.root, NEVER));
        }
        Blocking {
            index: self,
            prefix: prefix.masked(),
            time,
            stack,
        }
    }

    fn node(&self, at: u32) -> &Node<A> {
        let at = at as usize;
        &self.chunks[at / CHUNK][at % CHUNK]
    }

    fn node_mut(&mut self, at: u32) -> &mut Node<A> {
        let at = at as usize;
        &mut self.chunks[at / CHUNK][at % CHUNK]
    }

    fn part(&self, at: u32) -> Option<Part<A>> {
        let node = self.node(at);
        if active(Mutant::UnsentPartForgotten) {
            return None;
        }
        node.has_part.then(|| self.parts[&node.prefix])
    }

    fn alloc(&mut self, prefix: Nlri<A>, since: u64, kids: [u32; 2]) -> u32 {
        let node = Node {
            prefix,
            has_part: false,
            kids,
            since,
            low: since,
            cap: NEVER,
        };
        if let Some(at) = self.free.pop() {
            *self.node_mut(at) = node;
            return at;
        }
        if self.chunks.last().is_none_or(|c| c.len() == CHUNK) {
            self.chunks.push(Vec::with_capacity(CHUNK));
        }
        let full = (self.chunks.len() - 1) * CHUNK;
        let chunk = self.chunks.last_mut().expect("just made");
        chunk.push(node);
        u32::try_from(full + chunk.len() - 1).expect("under 2^32 nodes")
    }

    /// Begins a change at the root.
    fn start(&mut self) -> u32 {
        self.path.clear();
        self.root
    }

    /// Adds `at` to the path and goes on toward `prefix`, inside it.
    fn step_down(&mut self, at: u32, prefix: Nlri<A>) -> u32 {
        self.pass_down(at);
        self.path.push(at);
        let node = self.node(at);
        node.kids[bit(prefix, node.prefix.prefix_len())]
    }

    /// Puts `child` where the path's last node leads toward `prefix`.
    fn hang(&mut self, prefix: Nlri<A>, child: u32) {
        match self.path.last() {
            None => self.root = child,
            Some(&above) => {
                let way = bit(prefix, self.node(above).prefix.prefix_len());
                self.node_mut(above).kids[way] = child;
            }
        }
    }

    /// `at`'s own route has been waiting since `since`, if not longer.
    fn take(&mut self, at: u32, since: u64) {
        let node = self.node_mut(at);
        node.since = node.since.min(since);
        let (prefix, since, has_part) = (node.prefix, node.since, node.has_part);
        // A part that has not waited longer than the whole says nothing.
        if has_part && self.parts[&prefix].since >= since {
            self.parts.remove(&prefix);
            self.node_mut(at).has_part = false;
        }
    }

    /// The whole subtree takes `since`: its top now, the rest when a change
    /// goes that way.
    fn lower(&mut self, at: u32, since: u64) {
        if self.node(at).since != NEVER {
            self.take(at, since);
        }
        let node = self.node_mut(at);
        node.low = node.low.min(since);
        node.cap = node.cap.min(since);
    }

    /// Hands `at`'s cap to the nodes below it.
    fn pass_down(&mut self, at: u32) {
        #[cfg(test)]
        self.visited.set(self.visited.get() + 1);
        let cap = std::mem::replace(&mut self.node_mut(at).cap, NEVER);
        if active(Mutant::UnsentCapNotPassedDown) {
            return;
        }
        if cap != NEVER {
            for kid in self.node(at).kids {
                if kid != NIL {
                    self.lower(kid, cap);
                }
            }
        }
    }

    /// Brings the path up to date, from where the change was made to the
    /// root: earliest times again, and no node without a purpose.
    fn refresh_path(&mut self) {
        while let Some(at) = self.path.pop() {
            let node = *self.node(at);
            let kids = || node.kids.into_iter().filter(|&kid| kid != NIL);
            if node.since == NEVER && kids().count() < 2 {
                self.hang(node.prefix, kids().next().unwrap_or(NIL));
                self.free.push(at);
                continue;
            }
            let own = self.part(at).map_or(node.since, |part| part.since);
            self.node_mut(at).low = kids().fold(own, |low, kid| low.min(self.node(kid).low));
        }
    }
}

/// What [`UnsentIndex::blocking`] returns.
#[derive(Debug)]
pub struct Blocking<'a, A: IpAddress> {
    index: &'a UnsentIndex<A>,
    prefix: Nlri<A>,
    time: u64,
    /// Nodes to look at, the next one last, each with the cap of the nodes
    /// above it.
    stack: SmallVec<[(u32, u64); 8]>,
}

impl<A: IpAddress> Iterator for Blocking<'_, A> {
    type Item = Nlri<A>;

    fn next(&mut self) -> Option<Nlri<A>> {
        while let Some((at, cap)) = self.stack.pop() {
            #[cfg(test)]
            self.index.visited.set(self.index.visited.get() + 1);
            let node = self.index.node(at);
            if node.low.min(cap) > self.time {
                continue;
            }
            let inside = covers(self.prefix, node.prefix);
            if !inside && !covers(node.prefix, self.prefix) {
                continue;
            }
            let below = cap.min(node.cap);
            let way = (!inside).then(|| bit(self.prefix, node.prefix.prefix_len()));
            for i in [1, 0] {
                if node.kids[i] != NIL && way.is_none_or(|way| way == i) {
                    self.stack.push((node.kids[i], below));
                }
            }
            if node.since == NEVER {
                continue;
            }
            let waits = node.since.min(cap) <= self.time
                || self.index.part(at).is_some_and(|part| {
                    part.since <= self.time && part.prefix.overlaps(&self.prefix)
                });
            if waits {
                return Some(node.prefix);
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "unsent_tests.rs"]
mod tests;
