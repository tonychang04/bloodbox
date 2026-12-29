# AI code reviewers: scores

Bloodbox was built with several AI code reviewers on its pull requests. This is how they did.
Measured on 2026-12-29 from pull requests here, in [InsForge](https://github.com/InsForge/InsForge)
and in private repos.

**Result:** Devin Review behaves most like a senior infrastructure engineer, with Greptile
effectively tied. Those two are the ones we would keep for risky changes.

## Scores

| Rank | Reviewer | Score | Correct | Serious | Confidence |
|---|---|---|---|---|---|
| 1 | Devin | 79 | 29 of 30 | 12 (40%) | Medium |
| 2 | Greptile | 78 | 24 of 28 | 15 (54%) | Medium |
| 3 | CodeRabbit | 72 | 26 of 28 | 4 (14%) | Medium |
| 4 | Cubic | 71 | 40 of 48 | 1 (2%) | Medium-high |
| 5 | Macroscope | 67 | 20 of 28 | 6 (21%) | Low; mostly older reviews |
| - | Graphite | not scored | - | - | Never used |

Gaps of a few points are ties. "Correct" leaves out comments that were only partly right. "Serious"
is a real bug users or operators would hit, a security hole, lost data or lost money.

| Criterion (weight) | Devin | Greptile | CodeRabbit | Cubic | Macroscope |
|---|---|---|---|---|---|
| Technical correctness (20) | 98 | 93 | 96 | 88 | 80 |
| Architecture (20) | 79 | 83 | 72 | 68 | 65 |
| Suggestions (15) | 84 | 54 | 86 | 86 | 82 |
| Production failures (15) | 80 | 94 | 54 | 42 | 61 |
| Unique value (10) | 62 | 52 | 49 | 65 | 60 |
| Knows our preferences (10) | 50 | 75 | 60 | 75 | 40 |
| Signal to noise (5) | 97 | 96 | 75 | 58 | 75 |
| Cost (5) | 55 | 65 | 60 | 75 | 60 |

## How it was measured

- We took 172 random comments and removed the reviewer names. AI checkers (Claude) then checked each
  one against the code at the commit it was made on. 10 were from Cursor Bugbot, too few to rank.
- Suggested fixes were rated in a second pass, with the full comment text.
- Comments that were partly right count half towards correctness.
- "Knows our preferences", cost, and Cubic's unique value are our judgment. The other rows are scaled
  from the checks.

## Strengths and weaknesses

- **Devin:** finds failure-order and lifecycle bugs. Best: a failed resume destroyed the only saved
  copy of a sandbox ([#5](https://github.com/tonychang04/bloodbox/pull/5)). We saw no sign that it
  uses past feedback.
- **Greptile:** the highest share of serious findings. Best: a failed rename also deleted the
  replacement container ([InsForge #2076](https://github.com/InsForge/InsForge/pull/2076)). It often
  gives no fix.
- **CodeRabbit:** accurate, with good fixes, but mostly minor points. Best: clean-up could delete a
  paused sandbox's only save ([#5](https://github.com/tonychang04/bloodbox/pull/5)). It often skipped
  or paused reviews.
- **Cubic:** the widest coverage. Best: a missing file broke every standard install of a new service
  ([InsForge #1949](https://github.com/InsForge/InsForge/pull/1949)). A third of its sample was
  trivial.
- **Macroscope:** fast, with a few excellent finds, but the most wrong claims.

## Cost

List prices on 2026-12-29. The last column is an estimate: the list price of the reviews, divided by
all comments times the "Serious" share above.

- **Greptile, CodeRabbit and Cubic:** from 162 InsForge pull requests that all three reviewed.
  Greptile did 262 reviews and left 275 comments. CodeRabbit did 301 reviews, counted at $1 each, and
  left 473. Cubic left 1,405 on 132,734 changed lines, each counted once at $1 per 1,000.
- **Macroscope:** 6 reviews here with 14 comments, at its own average of $0.76 per review.

| Reviewer | List price | Per serious finding |
|---|---|---|
| [Devin](https://devin.ai/pricing) | $20 to $200 a month, then usage | No per-review price published |
| [Greptile](https://www.greptile.com/pricing) | $1 per standard review | about $2 |
| [CodeRabbit](https://www.coderabbit.ai/pricing) | $1 per 25 files; free on public repos | about $4 to $5 |
| [Cubic](https://www.cubic.dev/pricing) | $40 per seat a month, 40,000 lines each | about $4 to $5, very uncertain |
| [Macroscope](https://macroscope.com/pricing) | $0.05 per KB | about $2, weak data |
| [Graphite](https://graphite.com/pricing) | $20 to $40 per seat a month | Unknown |

## Is more than one worth it?

Two are, a third is not. On pull requests 3 to 5 here, all reviewers together raised 130 separate
problems, right or wrong. Devin and Greptile covered 43. Cubic would add 71, but only 1 of its 48
checked comments was serious.

## Limits

- The samples are small, and bugs that every reviewer missed are not measured.
- The reviewers did not all see the same pull requests.
- These are results on our code, with the settings and plans we had.
