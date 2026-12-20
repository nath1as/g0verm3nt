https://x.com/DavidSunok47/status/2123394363124523226

https://x.com/HowToPrompt__/status/2132381597676777600
https://capy.ai/blog/introducing-capy-swarms

https://x.com/superalesha/status/2133993585678917959
https://www.reddit.com/r/SATNA_PROJECT/comments/1ygr05h/anthropic_put_their_claude_building_blocks_on/
 Here are 5 repos worth opening tonight:

https://x.com/MishaIvanitskiy/status/2133993871415955903
https://github.com/NVIDIA/NOCA

1. Skills: the same document skills Claude uses

The instructions and scripts behind Claude's Word, PDF, PowerPoint and Excel handling are in the `skills/docx`, `skills/pdf`, `skills/pptx` and `skills/xlsx` folders. Add the repo to Claude Code with `/plugin marketplace add anthropics/skills` and every project starts from the same baseline. The repo has 206k stars.

[ https://github.com/anthropics/skills ]

2. Cookbooks: copy-paste recipes

Notebooks for tool use, vision, RAG, embeddings (via Voyage AI), sub-agents, prompt caching and cost optimization. Pick one recipe and skip weeks of trial and error.

[ https://github.com/anthropics/claude-cookbooks ]

3. Quickstarts: full working apps

Complete projects you can clone and adapt:
- customer support agent
- financial data analyst
- computer use demo
- browser use demo
- autonomous coding agent

Swap in your own data and you have a working app.

[ https://github.com/anthropics/claude-quickstarts ]

4. Courses: Anthropic's own prompt engineering tutorial

Runnable notebooks on API fundamentals, prompt engineering, real-world prompting, evals and tool use. The repo is now archived and read-only, but everything is still there to read and run.

[ https://github.com/anthropics/courses ]

5. Claude Code: see how they ship it

Anthropic's terminal coding agent. The repo has plugins, examples, a CLAUDE.md and the changelog, which show how they structure their own agent setup before you build yours.

[ https://github.com/anthropics/claude-code ]

The takeaway: your next Claude project shouldn't start from a blank chat. Start from the setup of the team that built the model.

Which of these are you opening first? I'm curious what everyone's building this weekend. 

https://www.reddit.com/r/singularity/comments/1yeykir/minimax_casually_drops_a_way_to_replace_expensive/

https://arxiv.org/abs/2612.02442
https://hatchery.build/blog/the-bitter-lesson-for-agent-memory

Optimize swarms (tpes + https://agent-sciences.org/blog/ams/ )

maybe: https://github.com/ashhart/tensorfold

use: https://github.com/kawre/mochi.nvim

permissions:
https://ut-infraai.github.io/2026/12/01/agent-harnesses-need-their-ebpf/

check
https://arxiv.org/abs/2611.33896
https://www.reddit.com/r/BestGitHubRepos/comments/1y3dmdq/openjarvis_personal_ai_on_personal_devices_15k/
https://www.reddit.com/r/SmallModel/comments/1y91eri/karpathy_says_1b_models_can_beat_most_current_llms/

window on present (presnt is all context of current state, history is all history) has to have some informational-theory ratio of being optimal

can we compress even the output to provide to just diffs/binary?
just give the entropy


full semantic  compression with analitic Abstraction

back:"What does it mean to ask questions? You identify the boundary of what is currently known, and guess at the spaces that lie beyond, which highlights the doors that might lead into them. That process is endless but formalizable, no? Conversely, the human mind is not endless. The AI will look at me and you and model what we know and what we may want to know, and which subset fits into our tiny minds, and how. Perhaps we have a future as consumers of toy mathematics. If we want to play with the big guys, we will have to become AI."

but we have formalized what a question is in Abstraction, can we use it or we can better formalize it if we cant yet (question and concept are the same thing, the form of question equals the form of the concept and the same signification composition structure is true for questions)


# plan
we develop this as a online service for customers
we use it ourselves and improve

separation of logic vs tui
i use tui

https://orca.dev/bots
typed subagents
swarm of different colors


Did you realize that a simple lookup table, acting on a suitable starting state, is sufficient for producing intelligence? This is actually how our computers work: the CPU (or GPU) has a table in which it associates machine code instructions with operations on memory. The program itself is just a pattern in memory that is being executed by repeatedly applying the same, unchanging lookup table.
The shortest lookup table that can be used to execute any possible program on a Turing machine tape was discovered by @stephen_wolfram
, it has only 2 states and 3 symbols. He also discovered a cellular automaton, rule 110, which can execute arbitrary programs by replacing a single black or white pixel based the pixel values of itself and its left and right neighbors. In principle, you can take any LLM and compile it into a form that can be executed by Wolfram's automaton.
