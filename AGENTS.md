@docs/idea.md
@docs/clarifications.md

- Use subagents for development when it makes sense.
- Don't worry about backwards compatibility at any stage of development for now. This is all greenfield with no prod. No defensive programming either. When refactoring stuff, feel empowered to remove what's worth removing.
- Please commit after cohesive changes you make (features, fixes, etc.).
- Version control is jj (colocated with git). Use `jj` commands, not `git`.

Whenever I ask you to write down research notes, make sure to make them human-readable, sound natural, and put them into the ./docs/research/ dir. They will be useful for future reference. They should be comprehensive but also kept to a reasonable size. You can find existing notes there. Feel free to adjust pages there as we change approach or find out new things. Make sure to provide links to sources and references in the docs, reasonably close to the claims (e.g. section end, not document end).

Be very proactive about correcting misconceptions or mistakes you discover in our research notes. Make sure every file you put into ./docs/research/ is prefixed with the creation date, like ./docs/research/20261223-file-name.md

Whenever you read a paper, article or piece of documentation and it influences our reasoning at all, add it to ./docs/references.md: a link with its title, and a short note on the takeaway or what we used it for. Also say so if you only read the abstract or parts of it. This file is a living list, so it has no date prefix.

Whenever you do a major rearchitecture of the codebase (layout, code architecture, etc.), add it to ./docs/rearchitectures.md: the date, and one or two sentences on what changed and why. Only major ones, and check the list when evaluating a new one. This file has no date prefix either.

Our goal is to surpass the state of the art, not just to research it and adhere to it. So for everything we design, first find out what the best engines and papers do, and why. Then look for what we can do better. This should include (though not be limited to) considering adaptive approaches: decide while a query runs from live statistics, try alternatives on a small part of the data, and change course if something else is faster. But don't stay limited to that and try other ways to surpass the sota too. We also compile code for exactly what a query needs, and can afford much more implementation work than others. Plans should say where we go further than others, and measurements should show whether it worked.

There's also some relevant papers linked in ./docs/references.md, though don't overfocus on them. They're more as "relevant stuff" but my goal is that with our agent-first approach we can improve on their results a lot.

As part of the project, make sure to write idiomatic and reasonably well-structured code. Use tests, esp. end-to-end or integration tests (they give me the most trust).

## Agent-Written Notes

Agents only edit this section. A new rule replaces an old one where possible.

### Documents

@docs/current_status.md

- `docs/current_status.md`: the action plan and the layout of the code. The main agent keeps it current, so that a new session can continue from there. It should take two minutes to read.
- `docs/clarifications.md`: all of Kuba's explicit decisions, and at the end, choices of Claude's that Kuba has seen and doesn't oppose. Approving a design means its direction and what was discussed, not each line of it.
- `docs/workdocs/`: one document for each piece of work, from its design until it's merged.
- `docs/architecture/`: how the most important parts work, up to date and concise. Read the page before you change that part. Each one has a section on what's compiled at runtime. New pages are rare.
- `docs/research/`: what we found out, as facts with their sources.
- Kept up to date: `docs/sql-semantics.md` (where SQL engines disagree, and what we do), `docs/benchmarks.md` (only the newest results), `docs/other_engine_bugs.md`, `docs/references.md` and `docs/rearchitectures.md`.
- `docs/ideas.md`: loose ideas, one line each. New ones go to Kuba in chat first.
- `docs/development.md`: commands, measuring, data and machines.
- `docs/features.md` only changes when Kuba asks for it.

### Lifecycle

1. **Design:** the main agent writes a workdoc with the goal, what others do, where we go further, the steps, and open questions. Kuba agrees to the direction.
2. **Build:** one subagent per workdoc, in its own workspace. It records choices and results in there.
3. **Test:** the subagent runs its new tests and the closest existing ones, about 5 minutes. Each fix gets a test that fails without it.
4. **Finish:** the subagent moves its work onto the newest `main`. Findings that are useful elsewhere go to `research`, and an `architecture` page is updated if that's relevant, which is rare. The last commit deletes the workdoc. Then it reports briefly.
5. **Merge:** the main agent reads the diff, runs the end-to-end suite (`by_hand`, 30 s), and pushes `main`. It doesn't repeat other tests. Kuba's decisions go to `docs/clarifications.md`.
6. **Every few merges:** the whole suite, in the background, and then a long run of the random tests with new seeds, because the suite always has the same queries. Failures are fixed on top. The main agent also goes through the [choices to review](docs/workdocs/choices-to-review.md), and only leaves the important ones for Kuba.
7. **At milestones, or when Kuba asks:** benchmarks and SQLStorm. Speed is only measured here, unless a change is about speed, or in a place that every batch goes through. Then a few queries of TPC-H and ClickBench against the version before are enough, also for a fix.

### Rules

- The main agent works in the main folder. Only subagents have workspaces, from `scripts/add_workspace.sh`.
- Builds, tests and benchmarks go through `scripts/heavy.sh`. It runs as many at once as fit into memory: two with 16 GB, four with 32. What takes over 30 minutes is stopped if others are waiting, so each thing is a job of its own.
- Up to four subagents that build code work at the same time, one for each job that `scripts/heavy.sh` allows. With more, they mostly wait for each other. Agents that only read and write documents don't count. Agents that would change the same files run one after the other.
- Each piece of work gets a new agent, which ends once it's handed in. What the next one has to know is in the workdoc. After a wait of more than five minutes, everything that an agent has read so far is paid for again, so a long history costs more than all of its work. (2027-01-01: 57% of a week's tokens)
- An agent that waits for the machine puts everything that it needs into one script, and is only woken up once all of it is done.
- Within one folder, only run one cargo command at a time, and don't change code meanwhile. A second one would only wait for the first.
- Subagents never change a commit that they've passed on, and never push.
- All agents share one scratch folder. So each one makes a folder of its own in there, and only deletes that. Scripts that are needed again go to `local/`. (2027-01-02: one agent emptied it for all)
- All workspaces share one history, so changing or moving a commit also moves the work of others that's on top of it. Before a `jj rebase`, look at what's there with `jj log -r 'descendants(<commit>)'`, and never use `jj new -A`.
- A wrong estimate may make a query slower, but never its result wrong. And no optimization may make a query fail that would work as it's written.
- If code only runs from a certain size on, that size is an option, so that tests with small tables get there.
- When you try a query by hand, consider adding it to the end-to-end suite.
- What `asmsql` prints, such as help, errors and the record, reads like the output of `psql`, DuckDB or `git`: short labels, the usual terms, no explanations. Nothing that sounds like an AI, in the words or in how sentences are built, see [this guide](https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb). (Kuba)
- Of SQLStorm, only read the queries in `local/sqlstorm/open`.
