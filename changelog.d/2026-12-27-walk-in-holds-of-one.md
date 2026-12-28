## 2026-12-27 (ironbgpd: a table walk moves in a hold of any size — issue #789)

With holds of the state lock limited to one prefix, a walk over the table got none of a hold while anything
else was pending. Urgent changes made without a pause then kept the table and End-of-RIB from a peer for good.
The daemon's own limit is 4,096 prefixes, where the tests do not show this. A hold with one prefix left now
goes to sending and to the walk in turn. Found by a random model in which urgent changes never pause.
