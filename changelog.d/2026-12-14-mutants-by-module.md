## 2026-12-14 (ironbgpd tests: the daemon's mutants are grouped by the file that checks them)

`daemon::mutants::Mutant` listed its variants in the order they were added, so every
change that added a negative control appended to the end of the enum, and any two
open changes that did so conflicted there. The variants are now grouped by the
source file that checks them, in path order, alphabetical within a group, and the
enum's documentation asks new variants to go in their group. A pure move: each
variant keeps its documentation unchanged, and no test or behavior changes.
