# blender-christmas-tree

129 step documents for building a Christmas tree in Blender, following
**Ryan King Art's Christmas Tree tutorial series** (2021):

- [Part 1](https://www.youtube.com/watch?v=9fCWQe9MkYs)
- [Part 2](https://www.youtube.com/watch?v=-ybwVTlpIus)
- [Part 3](https://www.youtube.com/watch?v=GsKEC3LXBtM)

The steps are paraphrased in our own words, carrying the exact values he
narrates (Branch Rings 100, Leaf Scale 0.085, ornament Metallic 1 /
Roughness 0.1, bulb emission strength 20). The tutorial itself is his;
credit is required, and the original transcript must not be republished.
Watch his videos for the full build — this pack is the memory your agent
follows, not a replacement for the tutorial.

## Use it

```sh
membrick import pack packs/releases/blender-christmas-tree
```

Then tell your agent (Claude Desktop or Claude Code with MCP for Blender
alongside Membrick):

> We are building the Christmas tree from the imported tutorial pack.
> Search Membrick for the next step, do it in Blender, then save progress
> (which step is done, what is next) so we can resume later. When we
> resume, search for the last completed step first.

Each step says what to do, the values to use, what it depends on, and
whether it is agent-executable, mixed, or manual. Progress memories
supersede each other, so a fresh session finds the current position and
picks up at the right step — Part boundaries make natural session breaks.

## Honest limits

- 42 steps are fully agent-executable, 73 are mixed, 14 are manual
  (downloading textures/HDRI, placing ornaments and cord by eye, add-on
  preferences, color-curve correction). Pre-stage the assets and the
  Sapling Tree Gen add-on before starting.
- A few values are not stated in the tutorial (exact render resolution,
  most color RGBs) and are flagged in the steps rather than invented.
- Pack version 1.1.0 is stored in step order. Each step also carries a
  structured `seq` filter, part and executable filters, and prev/next links,
  so an agent can address a step directly instead of relying only on content
  search.
