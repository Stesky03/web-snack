# Scheduler score: specification

The Scheduler computes the score. It is built from tunable parameters.

**Now:** only the waiting time is used, so URLs come out first in, first out. The other terms have a place in `Score` and a weight in `parameters.json`, but changing those weights has no effect yet.

| Term | Meaning | Proposed effect on priority |
|---|---|---|
| `a` | delay | longer delay lowers it |
| `b` | path length of the URL | longer path lowers it |
| `c` | waiting time, multiplied by the `aging` parameter | longer wait raises it (confirmed) |
| `d` | average request serve time | slower host lowers it |
| `e` | errors thrown | more errors lower it |
| `f` | non-linear function of the average HTTP content size | penalises websites with very large content |

The effects in the last column are proposals unless marked confirmed.

## Aging

`aging` is a multiplier on the time a URL has waited. A larger value makes starvation harder.

```
priority(now) = base + aging * (now - enqueued)
```

`base` stands for the other terms; higher priority is served first. `aging` comes from the `.json` parameters and must be finite and not negative; `0` disables aging **(proposed)**.

## Open points

- How the terms are combined, and their weights.
- The shape of `f`.
- Unit and path length measure (`b`): segments or characters.
- Whether `e` counts request failures, network errors or both, and whether old errors fade.
- Starting values of `d`, `e` and `f` for a host never contacted.
- Whether the per-host values behind `d`, `e` and `f` are part of the site metadata in the database.

## Constraint from `BinaryHeap`

A score in the heap does not change by itself.

- `c`: `aging * (now - enqueued)` is linear, so it orders URLs the same way as `-aging * enqueued`. The heap key `base - aging * enqueued` is fixed at insertion, so aging needs no heap updates. `enqueued` is measured from the start of the run, and is kept when a URL is pushed back.
- `a`, `d`, `e`, `f`: these change as a host is contacted. One option is to recompute the score when a URL is popped, and push it back if it has dropped.
