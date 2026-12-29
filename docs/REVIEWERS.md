# AI code reviewers: scores

Bloodbox was built with several AI code reviewers on its pull requests. This is how they did.
Everything here comes from this repo: pull requests 1 to 23, on 2026-12-29.

**Result:** Devin Review was the best, and behaved most like a senior infrastructure engineer.
Greptile was close behind.

## Scores

| Rank | Reviewer | Score | Checked | Right | Partly right | Wrong | Serious |
|---|---|---|---|---|---|---|---|
| 1 | Devin | 89 | 14 | 14 | 0 | 0 | 8 |
| 2 | Greptile | 85 | 14 | 12 | 2 | 0 | 8 |
| 3 | CodeRabbit | 80 | 14 | 14 | 0 | 0 | 3 |
| 4 | Macroscope | 75 | 14 | 11 | 3 | 0 | 2 |
| 5 | Cubic | 68 | 14 | 11 | 1 | 2 | 0 |
| 6 | Cursor Bugbot | 62 | 10 | 8 | 1 | 1 | 1 |

"Serious" is a real bug users or operators would hit, a security hole or lost data. The samples are
small, so gaps of a few points are ties. Graphify also reviewed some pull requests but wasn't scored.

| Criterion (weight) | Devin | Greptile | CodeRabbit | Macroscope | Cubic | Bugbot |
|---|---|---|---|---|---|---|
| Correct (20) | 100 | 93 | 100 | 89 | 82 | 85 |
| Understands the whole system (20) | 83 | 85 | 81 | 61 | 59 | 88 |
| Suggested fixes (15) | 86 | 82 | 89 | 96 | 82 | 0 |
| Serious problems (15) | 97 | 97 | 61 | 54 | 40 | 50 |
| Found what others missed (10) | 62 | 52 | 49 | 60 | 79 | 63 |
| Few trivial comments (5) | 100 | 93 | 86 | 100 | 64 | 80 |

The score is the weighted average of these rows.

## How it was measured

- We took 80 random comments and removed the reviewer names. AI checkers (Claude) then checked each
  one against the code at the commit it was made on. Partly right counts half.
- Suggested fixes were rated in a second pass, with the full comment text. Bugbot's comments don't
  include any.
- "Found what others missed" uses pull requests 3 to 5, where we grouped every comment by problem.

## Strengths and weaknesses

- **Devin:** finds failure-order and lifecycle bugs, and left almost twice as many comments as
  Greptile with the same share of serious ones. Best: a failed resume destroyed the only saved copy
  of a sandbox ([#5](https://github.com/tonychang04/bloodbox/pull/5)).
- **Greptile:** few comments, and more than half of those checked were serious.
- **CodeRabbit:** accurate, with good fixes. Best: clean-up could delete a paused sandbox's only save
  ([#5](https://github.com/tonychang04/bloodbox/pull/5)). It hit its review limit on 14 of the 23 pull
  requests.
- **Macroscope:** good fixes, but it only reviewed pull requests 1 to 4.
- **Cubic:** found by far the most, but nothing serious in the sample. It reviewed pull requests 1
  to 5, then reached its limit.
- **Bugbot:** understands how parts work together, but suggests no fixes.

## Is more than one worth it?

Two are. On pull requests 3 to 5, all reviewers together raised 130 separate problems, right or wrong.
Devin and Greptile covered 43. Cubic would add 71, but none of its 14 checked comments was serious.

## List prices

On 2026-12-29. Check for free plans for open source before paying.

| Reviewer | List price |
|---|---|
| [Devin](https://devin.ai/pricing) | $20 to $200 a month, then usage |
| [Greptile](https://www.greptile.com/pricing) | $1 per standard review |
| [CodeRabbit](https://www.coderabbit.ai/pricing) | $1 per 25 files; free on public repos |
| [Macroscope](https://macroscope.com/pricing) | $0.05 per KB |
| [Cubic](https://www.cubic.dev/pricing) | $40 per seat a month, 40,000 lines each |

## Limits

- The reviewers didn't all see the same pull requests, and plans and limits affected how much each
  one reviewed.
- Bugs that every reviewer missed are not measured.
