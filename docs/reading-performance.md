# Reading in pdf-next 0.20.0

The median page jump took **54.70 ms** in the 0.20.0 viewer and **126.35 ms**
in 0.19.3. That is a **56.7% shorter wait** in this test. A separate test of
page eviction found that the fixed viewer released all the detached text spans
we counted.

## Page jumps

We used Playwright with headless Chromium 161.0.8219.4 on Linux at 1500 × 900.
The [browser harness](../tests/browser/harness.mjs) served each revision's
`src/` files with the test backend. We compared `v0.19.3` (PDF.js 6.3.289)
with `4276e81` (PDF.js 6.5.438). The timing covers navigation after indexing.
Startup, disk access and the desktop webview are outside this measurement.

1. Generate `makePdf(book(400))` with [the browser fixture](../tests/browser/changes.mjs).
   Put an open Check review on the first 24 characters of the first line of
   every third page from 1 to 358, giving 120 reviews.
2. Wait for indexing and the review rows. Open Review, focus the first comment
   and select characters at offsets 2 through 4.
3. Scroll to the top of pages 10, 22, 35, 49, 63, 76, 108, 121, 164, 190, 203,
   238, 272, 298, 341, 355, 386 and 1. Allow 95 ms between jumps.
4. Time each jump from `scrollIntoView` to the animation frame after the page
   has a nonempty canvas, a text span and any expected review highlight.
   Check the badge count at every destination. Discard the first two timings
   in each run, then take the median of the 80 remaining times per version.

Each line below gives one run in execution order. Times are in milliseconds,
sorted within each run. The two middle values determine each run's median.

```text
Version  Median   16 measured jumps (ms)
0.19.3   126.70   122.6 123.3 124.1 124.5 124.9 125.9 126.2 126.7 126.7 126.8 127.0 127.5 127.9 128.0 128.7 137.0
0.20.0    54.70   53.5 54.3 54.4 54.5 54.5 54.6 54.7 54.7 54.7 54.7 54.7 54.7 54.7 54.8 54.8 55.3
0.20.0    54.70   54.4 54.5 54.6 54.6 54.6 54.7 54.7 54.7 54.7 54.7 54.7 54.7 54.8 54.8 54.8 54.8
0.19.3   125.90   122.6 122.6 122.7 123.2 124.7 125.0 125.2 125.8 126.0 126.1 127.3 127.7 128.7 136.3 136.4 137.4
0.19.3   127.05   110.4 117.1 123.6 125.6 125.6 126.2 126.9 127.0 127.1 127.1 128.5 128.8 136.9 137.0 138.9 139.4
0.20.0    54.70   54.6 54.6 54.6 54.7 54.7 54.7 54.7 54.7 54.7 54.7 54.7 54.7 54.8 54.8 54.8 54.8
0.20.0    54.65   54.4 54.4 54.5 54.5 54.5 54.6 54.6 54.6 54.7 54.7 54.7 54.7 54.7 54.7 54.8 54.8
0.19.3   126.25   116.5 123.2 123.3 123.4 124.5 124.6 125.1 126.0 126.5 128.5 129.0 129.2 136.8 138.2 138.6 138.7
0.19.3   126.00   112.1 119.1 119.6 121.1 122.6 124.7 125.7 126.0 126.0 128.6 129.3 132.8 133.7 134.8 145.2 150.3
0.20.0    54.70   54.2 54.5 54.6 54.6 54.6 54.6 54.6 54.7 54.7 54.7 54.7 54.8 54.8 54.8 54.8 55.0
```

A mutation observer on the review list counted **4,320 row removals** in each
0.19.3 run across all 18 jumps. In every 0.20.0 run it counted **zero**.
The original editor kept focus and its selection in all five 0.20.0 runs.

## Text retained after page eviction

We kept the document, reviews and PDF.js version (6.5.438) the same in both
runs. Only `pdf_viewer.mjs` changed, from `a06fc70` to the cleanup in
`e603534`. This isolates the cache fix from the PDF.js upgrade.

Each round visited 17 pages, advancing five pages at a time, then returned
to page 1. The four rounds began on pages 4, 94, 184 and 274. After each
round we waited 350 ms and requested garbage collection twice through
Chromium. We counted page highlighters still pointing to a detached first
text span, the spans in those layers and the review marks inside them.

| Jumps | Pages before | Pages after | Spans before | Spans after | Marks before | Marks after |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| 18 | 33 | 0 | 396 | 0 | 11 | 0 |
| 36 | 67 | 0 | 804 | 0 | 23 | 0 |
| 54 | 101 | 0 | 1212 | 0 | 35 | 0 |
| 72 | 135 | 0 | 1620 | 0 | 47 | 0 |

The comment editor kept focus and page 1 still showed its review after every
round. These counts describe discarded page content. The document, search
index and visible pages still use memory. The [browser regression test](../tests/browser/changes.mjs)
also checks that an evicted span can be collected and both overlapping
highlights return when the page is drawn again.
