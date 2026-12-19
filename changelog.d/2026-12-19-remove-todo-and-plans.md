## 2026-12-19 (docs: `TODO.md` and `plans/` are gone; open work is in GitHub issues)

`TODO.md` had 3,096 lines, most of them about finished work. Every entry was
checked against the code and the issues before it was removed. What was still
open and had no issue is now #666 (whole-table work in one state-lock hold,
gate PR-1), #667 (metrics), #668 (management API) and #669 (test tooling);
other entries were already in an issue, or are done, obsolete or dropped. The
removed text is in the git history before this change.

- Also removed: the old plans in `plans/` and two unused images.
- `AGENTS.md`: an idea that should outlive its PR goes into the umbrella issue
  of its area.
- References to `TODO.md` in documents and code comments name the issue, or are
  gone. Where documents said whole-table lock holds stay open in #107 (closed),
  they name #666.
- The `RFC.md` files no longer cite an RFC 4724 §3 "SHOULD" to suppress the
  Graceful Restart capability when the peer's Restart Time is 0. The RFC has no
  such clause.
