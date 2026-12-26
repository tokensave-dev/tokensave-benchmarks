# Paired agent inference

Run `tokensave-bench agent inference --runs benchmarks/agent-pilot/runs.json` for Markdown,
or add `--format json` for `tokensave-agent-inference/1`. The command runs offline. Keep the
original list and JSONL files to reproduce the result. The existing summary and release tables
remain descriptive. None of their outcomes set the margins below.

## Prospective decisions

Before collecting results, fix the tasks, models, arms, repetition counts and complete list of
main runs for the campaign. Keep each run separate. Do not select runs after looking at outcomes
or repeatedly test a growing list. Make one decision per planned contrast of a main run.
Pilots and calibrations have no decisions. The following policy treats a 10% change in cost as
practically important and tolerates a pass-rate loss smaller than 5 percentage points. These
are policy choices to review before use.

| Decision | Required evidence |
|---|---|
| Regressed | The pass difference upper bound is below −0.05, or the cost ratio lower bound exceeds 1.10. Either harm overrides a benefit on the other endpoint. |
| Improved | The cost ratio upper bound is below 0.90 **and** the pass difference lower bound exceeds −0.05. |
| Inconclusive | Every other case, including equality at a boundary and unverified controls. |

Use unrounded endpoints. A wide interval or a non-significant difference cannot establish
non-inferiority. A missing cost interval prevents a cost decision. A clear correctness regression
alone still counts.

## Eligibility

Use the plan, treatment metadata and manifest schedule to fix every pairwise contrast before
counting usable pairs. When comparing two treatment arms, the first arm shown is the reference.
The family includes incomplete contrasts even if an arm has no usable rows. A run needs every
planned repetition and arm exactly once. Exclusions, harness failures, treatment mismatches,
unknown treatment, missing treatment hashes, wrong version or model and incomplete rows prevent
decisions on the run. Outcomes must match the task grader and the terminal session state.
Duplicate trial records make the input invalid. Ordinary unsuccessful tasks stay in the paired
analysis, including their reported costs. A missing or nonpositive cost on either side makes the
entire cost estimate unavailable.

Decisions require the pinned task source and prompt, a clean identified runner build, program
hashes, checkout-only access, Bubblewrap, the expected sandbox checks and verified preflight.
These checks rely on the recorded manifest. They cannot authenticate the file or establish that a
campaign was registered before it ran. Older results missing these controls are exploratory.
Report their estimates with that qualification. Use new isolated runs to make decisions.

## Estimates and uncertainty

Each pair matches the same repetition within one run. Assume pairs are independent draws from
the same task conditions. Rotation spreads order effects but cannot remove dependence from a
shared provider cache or service load. Such dependence can invalidate the uncertainty estimates.

For **m** planned main contrasts the two-sided error allowance for each endpoint is
**a = 0.05 / (2m)**. This Bonferroni allocation provides at least 95% simultaneous coverage
under the assumptions. It allows contrasts to share arms.

- **Cost** uses the median of the individual treatment/reference ratios. The median for an even
  sample averages the middle two. The geometric mean shown alongside it is the exponential of the
  average paired log ratio. Neither statistic divides the separate arm medians. To obtain the
  median interval, find the smallest **k** with **P(Binomial(n, 0.5) ≥ k) ≤ a/2**. Use ascending
  order statistics **n − k + 1** and **k** (one-based). If no such k exists, the finite interval
  is unavailable. Ties at a margin never count toward exceeding it.
- **Correctness** uses (treatment-only passes − reference-only passes) / **n**. The denominator
  includes every usable pair, including concordant passes and concordant failures. Bound each
  discordance probability separately by exact Clopper–Pearson limits at **a/4** per tail.
  Subtract opposing bounds to cover the unconditional difference. The union bound is conservative
  even with dependent counts. Zero discordance still leaves uncertainty.

## Planning power

The report evaluates a fixed design scenario at the planned sample size. Assume complete valid
pairs, 80% of ratios strictly below 0.90, 1% reference-only passes, no treatment-only passes and
independence between the two outcomes. Cost power is **P(Binomial(n, 0.80) ≥ k)**. With zero
gains, correctness power sums the probabilities of loss counts under **Binomial(n, 0.01)** whose
upper loss bound is strictly below 0.05. Joint improvement power is the product under the stated
independence assumption. The JSON includes both components.

For a single contrast, even zero losses with zero gains cannot demonstrate non-inferiority at
20 pairs. The first possible sample size for that outcome is 99 pairs because **0.95⁹⁹ < 0.00625**.
Larger families require stronger evidence. These are scenario probabilities for planning, not
estimated probabilities that a published result is true.
