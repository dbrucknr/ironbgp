## Tests: the behaviour comparison covers the Partial bit (#669)

`headtohead --mode reference` now checks the Partial bit of optional transitive
attributes that a daemon passes on (RFC 4271 §5): kept when an earlier AS set it,
and set on an attribute the daemon does not recognise. The comparison ignored
attribute flags before, so it could not show the defect fixed in #511.
