# Case Study: Building a Christmas Tree from Imported Memory

**Status:** Working end-to-end demo
**Project:** A Blender Christmas tree built by following an imported Membrick memory pack
**Pack:** `blender-christmas-tree` v1.1.0, 129 step documents in structural step order

## Summary

I wanted to test a simple question. If a Blender tutorial lives in Membrick memory, can an agent import that memory into a fresh project and build from it, detail by detail, without starting from zero?

For this case study, I turned Ryan King Art's Christmas Tree tutorial into 129 paraphrased step documents, exported them as a Membrick memory pack, imported the pack into a new project, and used the imported steps to build the tree in Blender. The agent searched memory before each stage, executed the step in Blender, saved progress, and later resumed in a fresh process at the correct next step.

The result is not that Membrick builds a tree by itself. Blender does the building. Membrick holds the instructions, the exact values, the decisions, and the progress, so the agent does not have to guess or ask me to repeat them.

## Watch the build

<video controls preload="metadata" width="100%">
  <source src="https://cdn.jsdelivr.net/gh/RooAGI/Membrick@media/blender-christmas-tree-terminal-demo.mp4" type="video/mp4">
</video>

The video is a 98 second terminal recording of the real process, with waiting and rendering time compressed. A fresh project imports the pack, searches for the detail rich steps, executes each stage in headless Blender, saves progress, exits, resumes in a new process, and finishes the tree.

One honest note on the recording. The driver in this video is a script calling the real Membrick MCP server and real headless Blender. It is not Claude Code itself, because the `claude` CLI was not available on the machine used for the recording. The same flow runs inside Claude Desktop or Claude Code with the Membrick and Blender MCP servers. A live Desktop recording is still to come.

## The problem: the details are the first thing lost

Blender agents are useful inside one session. The trouble starts in the next chat. The agent no longer knows the project, the assets, or the decisions from last time. It asks again, re-inspects the scene, or guesses.

A tutorial makes the problem sharper. The look of Ryan King Art's tree does not come from one big idea. It comes from many small values stated along the way:

- Branch Rings 100
- Leaf Scale 0.085, Taper 0.8, Scale X 0.05, Variation 0.05
- Third rotation −20 degrees for the branch droop
- Ornaments in deep red and gold, Metallic 1, Roughness 0.1, and no silver because silver looks cold
- String light emission strength 20
- A tapered socket under a gold star

Those are exactly the details an agent forgets between sessions. They are also the details that make the tree look like the tutorial tree instead of a green cone with decorations.

## Credit first

The tutorial is Ryan King Art's work:

- [Part 1](https://www.youtube.com/watch?v=9fCWQe9MkYs)
- [Part 2](https://www.youtube.com/watch?v=-ybwVTlpIus)
- [Part 3](https://www.youtube.com/watch?v=GsKEC3LXBtM)

The pack contains paraphrased steps in our own words, carrying the values he narrates. It does not contain his transcript, model, project files, or assets. Every step document carries a source link with a timestamp. If you use the pack, watch his videos and credit him.

## From tutorial to memory pack

I split the three part tutorial into 129 step documents. Each step has a title, a paraphrased instruction with the exact stated values, the expected result, prerequisites, the previous and next step, and an honest execution flag:

| Step type | Count | Meaning |
| --- | ---: | --- |
| MCP | 42 | The agent can execute the step through Blender tools |
| Mixed | 73 | Agent work plus some hand work or judgment |
| Manual | 14 | A person has to do it, such as downloads, add-on setup, placement by eye, or color correction |

The steps were loaded into Membrick memory and exported as the `blender-christmas-tree` pack. A pack is a directory with a `pack.json` manifest and a `documents.jsonl` file. The manifest carries the name, description, author, source, license note, tags, document count, and an ordered sequence of document IDs. The documents are the memory itself, so the pack is portable and reviewable. It is not a copy of a local index directory.

Pack v1.1.0 also makes the order structural. `documents.jsonl` is written in step order from 1 to 129. Each step carries a queryable `seq` filter, structured part and executable filters, and prev/next links. An agent can address step 1 directly with a `{"seq": 1}` search filter instead of hoping a phrase such as “first step” ranks well, and it can navigate from step 36 to step 37 through the link.

That distinction matters. Another person does not need my machine, my index files, or my session. They import the documents into their own project, Membrick indexes them locally, and their agent can search and navigate the same steps.

## The build

The recorded build starts with an empty project.

```bash
membrick install claude-desktop project
membrick import pack packs/releases/blender-christmas-tree project
```

Import reports `added 129`. Re-importing the same pack reports `added 0, updated 129`, so a newer pack version updates in place instead of duplicating every step.

Then the loop is plain:

1. Search Membrick for the next detail.
2. Read the step and its exact values.
3. Execute the stage in Blender.
4. Render or inspect the result.
5. Save progress as a memory, superseding the previous progress memory.

The video shows the detail rich stages end to end. Sapling tree generation comes first, with Branch Rings 100, the custom shape values, rotation −20 degrees, and Leaf Scale 0.085. The tree generated in the recording has 800,324 needle vertices. Then come the cord and bulbs, with Roughness 0.4 and emission strength 20. Then the star and tapered socket. Repetitive placement, setup, and compositing steps are compressed in the video and labeled on camera.

## The session boundary

Halfway through, the process exits. This is the part that usually breaks an agent workflow. A new chat has no memory of the old one unless something outside the chat kept it.

In the recording, a fresh process searches for tutorial progress. Membrick returns the latest progress memory at rank 1:

> completed star and tapered socket through step 79. Next step: ornaments, step 87.

The build resumes from there. Ornaments go on in deep red and gold, with Metallic 1 and Roughness 0.1. Presents and final lighting follow, and the finished tree is shown full screen.

Progress works because each new progress memory supersedes the previous one. There is one current answer to "where are we", not a pile of old progress notes competing in search.

## Receipts

These are the checks behind the video.

| Check | Result |
| --- | --- |
| Pack import into a fresh project | `added 129` |
| Re-import of the same pack | `added 0, updated 129` |
| Search `download bark texture HDRI` | Step 1 at rank 1 |
| Search with filter `{"seq": 1}` | Step 1 at rank 1 |
| Search with filter `{"seq": 37}` | Step 37 at rank 1 |
| Pack file order | `documents.jsonl` and manifest sequence both run from step 1 to step 129 |
| Step navigation | Step 36 links next to step 37, and step 37 links back to step 36 |
| Search `branch rings leaf scale` | Step 18 at rank 1, Step 9 with Branch Rings 100 at rank 2 |
| Search `emission strength` | Step 60 at rank 1, emission strength 20 |
| Search `ornament material settings` | Step 87 at rank 1 |
| Resume after progress through step 36 | Rank 1 progress memory naming step 37 as next |
| Resume in the recorded build | Rank 1 progress memory naming step 87 as next |
| Blender adapter coverage | 39 asset kinds indexed from a scene dump |
| Headless Blender test | Blender 4.5.18 LTS and 5.3.1, scene dump to ingest to search |

The Blender adapter is the other half of project memory. A small script inside Blender writes a JSON scene dump next to the `.blend` file. Membrick indexes one document per data-block, covering objects, materials, collections, node groups, images, armatures, actions, particles, lights, cameras, linked libraries, Asset Browser catalogs, and the long tail of Blender asset types. The agent can then search the project it is working on, not only the tutorial it is following.

## The same pack as a Harbor task

The pack is Membrick's native format, but it can also be exported as a [Harbor](https://docs.harborframework.com/tasks/overview) multi-step task:

```bash
membrick export pack blender-christmas-tree --format harbor
```

The exporter maps the pack manifest to `task.toml`, groups the sequenced documents by tutorial part into Harbor steps, embeds the pack in the task environment, imports it at image build, and declares Membrick as a stdio MCP server. The generated Christmas tree task has three steps covering 36, 44, and 49 tutorial steps. Its instructions preserve the step order and subtle values, and its verifier scripts write Harbor rewards.

That gives the same memory two uses. A person can import the pack and build the tree. An evaluation can run the Harbor task and measure whether an agent can build it, with or without the imported memory. The generated task follows Harbor's documented schema and its verifier logic was exercised locally. It has not yet been run through Harbor's own CLI or built as a Docker image.

Related work:

- [PR #157](https://github.com/RooAGI/Membrick/pull/157) adds the Claude Desktop install target.
- [PR #158](https://github.com/RooAGI/Membrick/pull/158) adds the Blender adapter covering all asset types through scene dumps.
- [PR #159](https://github.com/RooAGI/Membrick/pull/159) adds memory pack export and import through the CLI and MCP tools.
- [PR #161](https://github.com/RooAGI/Membrick/pull/161) adds structural pack ordering and Harbor task export.
- [PR #162](https://github.com/RooAGI/Membrick/pull/162) adds the packs folder and the ordered Christmas tree release pack.

## Try it

With a Membrick build that includes memory packs and structural ordering, the flow is:

```bash
# Point Membrick at your Blender project folder.
membrick install claude-desktop ~/Blender/christmas-tree

# Import the tutorial pack.
membrick import pack packs/releases/blender-christmas-tree ~/Blender/christmas-tree
```

Run MCP for Blender and Membrick side by side in Claude Desktop, restart Desktop, and confirm both tool sets are visible. Then add this to your project instructions:

```text
You are building a Christmas tree in Blender by following a tutorial
stored in Membrick memory (pack: blender-christmas-tree, 129 steps).

- At the start of every session, search Membrick for
  "tutorial progress next step". If a progress memory exists, resume
  at the step it names. If none exists, start at step 1 by searching
  with the filter {"seq": 1}.
- For each step, address it directly with its seq filter when you know
  the step number, or search by title and key values when you do not.
  Read the full step, follow its prev/next links, and use the exact
  values given.
- After finishing a step, save progress with add_memory and supersede
  the previous progress memory, so only the latest progress is current.
- For manual steps, tell me what I need to do by hand and wait.
- Credit: this follows Ryan King Art's Christmas Tree tutorial.
```

In Claude Desktop, memory is agent-driven. Desktop has no automatic capture, so the instruction block matters. The agent has to search before it acts and save decisions as it goes. That is still a large step up from starting every chat at zero.

## Honest limits

This demo proves memory, search, import, execution of the detail rich stages, progress, and resume. It does not prove that every tutorial step can run unattended.

- 14 steps are manual and 73 are mixed. Texture and HDRI downloads, Sapling add-on setup, ornament and cord placement by eye, and RGB curve color correction need a person or careful judgment.
- Some assets should be staged before building: the Bark001 texture, Artist Workshop HDRI, fabric and wrapping paper textures, and the Sapling add-on.
- Sequence addressing is exact only for now. A `seq` filter can address one step directly, but there is no range query yet for requests such as steps 37 through 44.
- The Harbor export follows the documented task schema and its generated verifier was exercised locally, but the generated task still needs validation through Harbor's own CLI and a Docker image build.
- The tree in the video uses procedural bark and area lights. It does not use Ryan King Art's model, textures, HDRI, or hand placement, so it does not match his final render. It is recognizably built from his method, and it still falls short of his artistry.
- The live Claude Desktop loop still needs filming on a Mac. The terminal recording proves the process with real tools. The Desktop recording will prove the experience most Blender users will actually have.

## What this establishes

A tutorial can become memory. Memory can become a pack. A pack can move to a fresh project and let an agent start building immediately, with the subtle details intact, structural step order, and a clear place to resume after the session ends. The same pack can also become a Harbor task, so the build can be measured as well as followed.

That is the point of Membrick in Blender. Not AI built into Blender. Memory for your agent, kept locally, holding what is still true.
