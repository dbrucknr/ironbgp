## 2026-12-27 (ironbgp-stress: time urgent changes beside a second peer — issue #789)

`limits peers` runs one ironbgpd with two receivers and times urgent changes to the first while the second is
well, is sent the whole table, or has stopped reading. With up to 6 million routes none took more than 11 ms.
Five new controls, one with nothing broken.
