@idea.md
@clarifications.md

- Use subagents for development when it makes sense.
- Don't worry about backwards compatibility at any stage of development for now. This is all greenfield with no prod. No defensive programming either. When refactoring stuff, feel empowered to remove what's worth removing.
- Please commit after cohesive changes you make (features, fixes, etc.).
- Version control is jj (colocated with git). Use `jj` commands, not `git`.

Whenever I ask you to write down research notes, make sure to make them human-readable, sound natural, and put them into the ./research/ dir. They will be useful for future reference. They should be comprehensive but also kept to a reasonable size. You can find existing notes there. Feel free to adjust pages there as we change approach or find out new things. Make sure to provide links to sources and references in the docs, reasonably close to the claims (e.g. section end, not document end).

Research notes in @./research/ record what we've learned: facts, each with a source, plus open questions. They can also include designs we've discussed, kept apart from the facts and always marked as either a **plan** (we agreed to build it) or a **loose idea** (we might try it, no commitment). Only turn an idea into a plan when I agree to it. Don't put recommendations, plans we haven't agreed on, spike or PoC proposals, or your own inferences in them unless I explicitly ask. If an inference is needed to connect facts, label it as such and keep it short. Share suggestions and new design ideas in chat first; I'll decide whether they get written down. When you record something I told you, or something from a meeting, say where it came from, and keep it apart from what you verified yourself. When providing me as the source, attribute it to Kuba (my name).

Only treat something as a rule or a decision of mine if I explicitly said it or agreed to it. If you add details of your own when you write down what I said, mark them as yours, such as with "(Claude)", and never present them to me as my rule. Your own choices aren't binding: change them when there's a good reason, and tell me. The same goes for long designs and plans: I usually only read a summary of them, so if I approve one, I agree to the direction and to what I explicitly discussed or decided, and not to each line of it.

Be very proactive about correcting misconceptions or mistakes you discover in our research notes. Make sure every file you put into ./research/ is prefixed with the creation date, like ./research/20261223-file-name.md

Whenever you read a paper, article or piece of documentation and it influences our reasoning at all, add it to ./research/references.md: a link with its title, and a short note on the takeaway or what we used it for. Also say so if you only read the abstract or parts of it. This file is a living list, so it has no date prefix.

Whenever you do a major rearchitecture of the codebase (layout, code architecture, etc.), add it to ./research/rearchitectures.md: the date, and one or two sentences on what changed and why. Only major ones, and check the list when evaluating a new one. This file has no date prefix either.

Our goal is to surpass the state of the art, not just to research it and adhere to it. So for everything we design, first find out what the best engines and papers do, and why. Then look for what we can do better. Always consider adaptive approaches: decide while a query runs, from exact numbers and measured performance instead of estimates, try alternatives on a small part of the data, and change course if something else is faster. But don't stay limited to that. We also compile code for exactly what a query needs, and can afford much more implementation work than others. Plans should say where we go further than others, and measurements should show whether it worked.

There's also some relevant papers in ./research/papers, though don't overfocus on them. They're more as "relevant stuff" but my goal is that with our agent-first approach we can improve on their results a lot.

Also, note the current state of our project as well as additional learnings I bring you in @current_status.md

The main agent always keeps the current action plan at the top of current_status.md, and updates it right away whenever something changes: when we decide something, when work starts, finishes or gets stuck, and when the order changes. It says what's running right now and who does it, what comes next and in which order, and what's waiting for me. It should be enough to continue from there after a compaction, or in a new session. Other agents don't edit that file.

As part of the project, make sure to write idiomatic and reasonably well-structured code. Use tests, esp. end-to-end or integration tests (they give me the most trust).

## Agent-Written Notes

### Placeholder Section

- Placeholder Note
- Other Placeholder Note
