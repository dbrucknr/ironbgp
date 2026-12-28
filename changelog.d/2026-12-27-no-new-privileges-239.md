## 2026-12-27 (docs, e2e: what `no-new-privileges` does to the image's capabilities — issue #239)

With Docker's `no-new-privileges`, ironbgpd keeps its two capabilities while it is the container's own command, as
in the image, and holds neither when another process starts it, such as `--init` or a shell script. The deploy guide
said only that it might lose them. An e2e test checks both.
