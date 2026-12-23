# TokenSave skills under test

Inventory of 2026-12-23. It covers every repository of the organization and the open pull
requests of `tokensave-plugins`.

| Agent | Skill | Source | Size | Body | SHA-256 |
|---|---|---|---:|---:|---|
| Codex | `code-exploration` | `tokensave-plugins` `main`, last changed in `0574ca2ecd6c` | 1,124 bytes | 877 bytes | `444afb4167ca…` |
| Antigravity | `tokensave-code-exploration` | `tokensave-plugins` `main`, last changed in `bb50fc15cd86` | 1,097 bytes | 863 bytes | `5d662e052813…` |
| Claude Code | `code-exploration` | [tokensave-plugins#31](https://github.com/tokensave-dev/tokensave-plugins/pull/31) at `c5384fea700f`, not merged | 1,023 bytes | 819 bytes | `c0f6f29136b8…` |

- **No other agent has a skill.** `tokensave install --agent claude` writes rules, not a skill.
- **Caveman** is a separate product. TokenSave only detects it, so it is not a TokenSave skill.
- **Dependencies:** every skill needs the TokenSave MCP server and an indexed repository. The
  bodies name `tokensave_context`, `tokensave_search`, `tokensave_status`, `tokensave_callers`,
  `tokensave_callees` and `tokensave_read`.
- **Activation in Claude Code:** the name and description are listed in the context of every
  session. The body is loaded only if the agent calls the `Skill` tool. The other two agents were
  not checked.

## Arms

| Arm | TokenSave tools | Skill | Runner |
|---|---|---|---|
| A, native baseline | Off | Off | `baseline` |
| B, tools only | On | Off | `tokensave` |
| C, skill only | Off | On | N/A |
| D, tools and skill | On | On | `tokensave_skill` |

**Arm C does not apply to any of the three skills.** Their text only explains how to use
TokenSave's tools and says to use the agent's own tools otherwise. A run without the tools would
measure that failed dependency, not the skill. So the comparisons C−A and D−C and the interaction
effect are not estimated.

**Only the Claude Code skill can be tested,** because the runner starts only Claude Code. Running
the Codex or Antigravity text in Claude Code would test a skill that no user has. With one skill,
D−B is also the test of removing it.

## How the runner tests a skill

```sh
tokensave-bench agent run --skill SKILL.md --task helix-home-path-callers …
```

- **Delivery:** the runner builds a plugin with this one skill and no hooks, MCP server or
  commands, and passes it with `--plugin-dir`. Rules text is not used in this comparison.
- **Same environment in every arm:** each arm has the `Skill` tool. Claude Code's bundled skills
  are disabled, except `doctor` and `plugin-authoring`, which version 2.1.354 keeps in every arm.
  This differs from runs without `--skill`, so compare arms only within one run.
- **Checked per session:** the skill must be offered in arm D and nowhere else. Otherwise the
  trial is an `mcp_treatment_mismatch`.
- **Recorded:** the manifest has the skill's name, size and SHA-256. For arm D the report counts
  the trials in which the skill was `available`, `activated` (the agent called it) and `loaded`
  (its text reached the context), and the size of each loaded text.
- **Login:** a token is required. With an API key the runner uses `--bare`, which does not list
  skills for the model.

## Results

| Run | Skill activated | Tools and skill against tools only (D−B) |
|---|---:|---|
| [Caller search, Haiku 4.5, 20 pairs](results/2026-12-23-helix-home-path-callers-skill-20) | 0 of 20 trials | Cost ratio 0.98 (0.76 to 1.25), no difference shown |

This run tests offering the skill. Its text was never loaded, so the run says nothing about how
useful the text is.
