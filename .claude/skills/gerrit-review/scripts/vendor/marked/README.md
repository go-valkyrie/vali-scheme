# marked, vendored

`marked.esm.js` and `LICENSE` are copied unchanged from the npm package
`marked` 18.4.2 (`lib/marked.esm.js`), whose tarball has the integrity
`sha512-EHujIgGWudiac7qfNcbxZNaxyQej0dGsZhcxGzbnO4HeqaAntrvOnVE5RGrDRMMLjnmooblSINei/xD05Ma0wQ==`.

Gerrit's web UI renders comments and review messages with marked
(`gr-formatted-text`, `gr-marked-element`), at `^18.0.3` since Gerrit 3.15,
which GerritHub runs. `../../shape.mjs` reads a review summary with the same
library and options, so `review.sh check` judges the summary as Gerrit
shows it. To update it, take the same file from a newer 18.x tarball (or the
major Gerrit moves to), and record its version and integrity here.
