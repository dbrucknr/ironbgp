## Tests: a soak runs for as long as it is judged by (#286)

The soak stopped by a clock that included the last cycle's checkpoint, and was
judged by its phases alone, so a run could fail as milliseconds too short. Both
now use the phases, and the run does another cycle instead. No limit changed.
