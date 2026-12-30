## 2026-12-29 (ironbgpd: what is owed to nobody does not stay pending — issue #834)

A prefix announced and withdrawn again before its UPDATE went stayed in the session's list of pending prefixes until the
session had room, and so did a time for each batch of changes. With a peer that takes nothing, both grew with every new
prefix. Such a prefix is now dropped at once, and a batch's time when nothing of the batch is pending.
