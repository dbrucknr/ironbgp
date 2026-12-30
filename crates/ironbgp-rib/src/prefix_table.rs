//! [`PrefixTable`]: a table of entries that carry their own prefix, so that
//! the prefix is stored once (ADR-084, ADR-113).

use ipnetx::interfaces::IpAddress;
use ironbgp_types::Nlri;

use crate::{canonical::CanonicalNlri, growing::GrowingTable};

/// An entry of a [`PrefixTable`].
pub(crate) trait Prefixed {
    type Addr: IpAddress;

    /// The entry's prefix, canonical, by which the table finds it.
    fn prefix(&self) -> Nlri<Self::Addr>;
}

/// Entries by prefix, one each: a [`GrowingTable`] hashed by the prefix each
/// entry carries. A map would hold every prefix twice.
#[derive(Clone)]
pub(crate) struct PrefixTable<T> {
    pub(crate) table: GrowingTable<T>,
    hasher: ahash::RandomState,
}

impl<T> Default for PrefixTable<T> {
    fn default() -> Self {
        Self {
            table: GrowingTable::new(),
            hasher: ahash::RandomState::new(),
        }
    }
}

impl<T: Prefixed> PrefixTable<T> {
    pub(crate) fn get(&self, key: CanonicalNlri<T::Addr>) -> Option<&T> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table.find(hash, |entry| entry.prefix() == key.nlri())
    }

    pub(crate) fn get_mut(&mut self, key: CanonicalNlri<T::Addr>) -> Option<&mut T> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table
            .find_mut(hash, |entry| entry.prefix() == key.nlri())
    }

    /// Stores `entry`, and returns the one with its prefix that it replaces.
    pub(crate) fn insert(&mut self, entry: T) -> Option<T> {
        debug_assert_eq!(entry.prefix(), CanonicalNlri::new(entry.prefix()).nlri());
        let Self { table, hasher } = self;
        let prefix = entry.prefix();
        let hash = hasher.hash_one(prefix);
        table.insert(
            hash,
            |held| held.prefix() == prefix,
            entry,
            |held| hasher.hash_one(held.prefix()),
        )
    }

    /// Stores `entry`, whose prefix the table does not hold.
    pub(crate) fn insert_new(&mut self, entry: T) {
        debug_assert_eq!(entry.prefix(), CanonicalNlri::new(entry.prefix()).nlri());
        let Self { table, hasher } = self;
        let hash = hasher.hash_one(entry.prefix());
        table.insert_new(hash, entry, |held| hasher.hash_one(held.prefix()));
    }

    pub(crate) fn remove(&mut self, key: CanonicalNlri<T::Addr>) -> Option<T> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table
            .remove(hash, |entry| entry.prefix() == key.nlri())
    }
}
