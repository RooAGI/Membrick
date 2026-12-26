# Lexical expansion data

`word_relations.bin` is the dictionary behind query-side synonym expansion in
`src/query_expansion.rs`. It is compiled into Membrick and read in place, in the
FlatBuffers format of `schemas/word_relations.fbs`.

It is made from `wordnet_subset.json.gz` and `conceptnet_subset.json.gz`. After
changing either of them, or how words are normalized, write it again:

```bash
cargo test --lib write_word_relations -- --ignored
```

A test fails when the file does not match its sources.

## Provenance

- **WordNet**: all single-word lemmas from Princeton WordNet 3.0, with
  same-synset lemmas as `Synonym` edges (confidence 0.95). ~57k entries.
- **ConceptNet**: ConceptNet 5.7 assertions dump
  (`conceptnet-assertions-5.7.0.csv.gz`), `Synonym`/`SimilarTo`/`RelatedTo`
  edges touching the WordNet lemma vocabulary. `RelatedTo` edges below
  confidence 0.82 are dropped at generation time because the Rust loader
  (`CONCEPTNET_MIN_CONFIDENCE`) would discard them anyway. `RelatedTo` is
  treated as symmetric (the dump usually asserts one direction).

## Regenerating

```bash
# WordNet dict: unpack nltk_data/packages/corpora/wordnet.zip to a dir
# containing data.noun / data.verb / data.adj / data.adv
python3 scripts/build_lexical_subsets.py \
  --seed-terms <(python3 scripts/wordnet_lemma_seeds.py) \
  --wordnet-dict ~/nltk_data/corpora/wordnet \
  --compact
python3 scripts/build_lexical_subsets.py \
  --seed-terms ~/workspace/lexical/wn_seeds.txt \
  --conceptnet-assertions ~/workspace/conceptnet/conceptnet-assertions-5.7.0.csv.gz \
  --compact
```

Tunable knobs: `--min-conceptnet-weight` (default 1.0),
`--min-relatedto-confidence` (default 0.82, must match the loader),
`--max-related-per-term` (default 12).
