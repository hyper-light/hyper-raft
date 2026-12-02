# Timing: failure detection and elections from measurement

How hyper-raft decides when a leader is gone and how long an election waits, on one laptop and
on a fleet with millions of groups, from what it measures and nothing it picks. Sources and what
each establishes are in `docs/research/timing.md`.

## 1. What was wrong

The core inherited raft-rs's shape: every group ticks, every leader heartbeats every follower
every `heartbeat_tick`, every follower runs an election timer of `election_tick` ticks, and the
tick is a duration the application chooses. Each of those is a constant someone picks. The E2E
harness made it worse by computing a tick and budgets for one test on one loopback interface.
None of it survives a fleet: links differ by orders of magnitude, conditions change by the
minute, and per-group heartbeats grow with the number of groups, not the number of machines.

`hyper-timing` (from focal-timing and slates' timing law) already measures each path and derives
a group's timing from it, and is the place this design lands: its `PathEstimate` trait, the
durable-acknowledgement tail it adds to a path's round trip (mantle audit §11.7), its election
timer counted in the owner's periods so a starved node waits instead of campaigning, its election
priority and its window budget (`REPAIR_ROUND_TRIPS`, a protocol fact) stay. Its picked numbers
went in L-1 (§2.3, "The election law"): `ELECTION_MARGIN = 10` (Raft's "order of magnitude" read
as a multiplier, for the base and the span alike, and a cap on a round's extensions),
`PATH_WINDOW = 16`, and `GRANULARITY_NS`, RFC 9002's 1 ms, which is QUIC's assumption and not this
machine's timer.

## 2. The design

### 2.1 Failure detection belongs to node pairs, not groups

One detector per ordered pair of nodes that share a group, shared by every group they share
(CockroachDB's coalesced heartbeats and store liveness; TiKV's hibernated regions). A group runs
no election timer and its leader sends no heartbeat of its own: a follower campaigns when its
detector of the leader's node suspects it, and a leader steps down when its detectors suspect a
majority of a group's followers (check-quorum). The cost is per peer, bounded by placement, and a
group with nothing to replicate sends nothing.

A heartbeat is sent only after the sender's log device took a write and flush within the period
(CockroachDB's store liveness): a node whose disk stalls stops being trusted, as a crashed one
does.

### 2.2 Each detector is NFD-E, configured to minimize unavailability

Each detector is Chen, Toueg and Aguilera's NFD-E: heartbeats every `η`; the receiver trusts the
sender while a heartbeat is fresh, freshness point `τ_i = EA_i + α` from the expected arrival
time `EA_i`, estimated from recent arrivals. A crash is detected within `E(D) + α + η`
(Theorem 4), whatever delays and losses do.

**Where it errs.** After heartbeat `h`, the latest taken, the freshness point in force is
`τ_{h+1} = EA_{h+1} + α`, and the next heartbeat taken ends the gap it judges. The receiver
suspects a live sender exactly when that heartbeat comes past `τ_{h+1}`: each heartbeat taken is
the one mistake its predecessor's freshness point can make, and its lateness
`ℓ = A − EA_{h+1}` past the expected arrival the point was set from (with any move of the
sender's interval expected, §2.8) is the one quantity the detector compares with `α`. A slot the
sender skipped while it was stalled, or one the network lost, is no heartbeat taken: it lengthens
the next one's lateness and is nothing else. A sender's stall is delay, as Chen et al.'s model has
it (a process that is slow is not crashed, and its messages are delayed), not a run of losses.

**The bound, per arrival.** For latenesses of mean `μ` and variance `V`, Cantelli's one-sided
inequality bounds `Pr(ℓ − μ ≥ x) ≤ V/(V + x²)` for any distribution with those moments, and a
lateness past every one the estimate has seen, which no variance can know of, is counted at its
distribution-free chance `u = 1/(m + 1)` over the estimate's `m` independent arrivals (Rényi's
record law; §2.6, item 3):

    β(α) = u + (1 − u)·V/(V + (α − μ)²)   past the mean, and 1 at or below it.

One factor, whatever the heartbeats the margin holds: it assumes no independence between
heartbeats, so any margin is admitted and no correlation time floors the interval, and it has no
loss term, a lost heartbeat being the next one's lateness. The bound on detection still holds for a
sender that stops for good: its last heartbeat's freshness point passes `E(D) + α + η` after its
schedule, whatever the latenesses were.

Theorem 7 bounded the mistakes through a product over the heartbeats still fresh at a freshness
point, each factor `(V + p_L·x_j²)/(V + x_j²)`, `x_j = α − jη`, with the loss `p_L`: the detector
judged at every freshness point, its heartbeats lost independently of their delays. On a stream
from a host that stalls, two things defeat it (§2.9, "On real detectors", and `docs/benchmarks.md`,
"The detector model, at its causes"). A stall is one late sender, a burst of consecutive slots it
skipped, and counted as independent losses it fed `p_L` at 23–45 % on Linux and 6–8 % on macOS, of
which 1–4 % was lost on the wire; every factor is at least `p_L`, so margin bought nothing. And the
product's independence, refuted on every trace below the correlation time `T_c` (§2.6, item 6),
held the margin to one heartbeat, `α < η − G`, a cap that left no margin at all where `G ≥ η`. Of
3,398 configured Linux pairs, 268 got `α = 0`, a detector that suspects at every expected arrival,
and 1,475 a `U` above one; on macOS 1 and 312 of 608. Each cause holds its share of them: with the
wire's loss in place of the skipped slots and the cap kept, `U`'s mistake term stayed at one or more
in 1,294 of the 1,475 Linux pairs (283 of 312 on macOS); without the cap, a margin brought it below
one in 534 of them with the skipped slots as losses (253 on macOS) and in 1,377 with the wire's loss
(306). The per-arrival bound has neither: each freshness point is judged by the one heartbeat that
ends its gap. SWIM's probe detector (§2.7) judges each probe alone too, by the same one factor:
a pair's probes never overlap, so the margin it held under `η − G` to keep Theorem 7's product to
one factor went the same way (2026-10-10).

**What it minimizes.** Chen et al. configure `η` and `α` from requirements an application states.
hyper-raft has no such application, and a requirement it chose would be a constant it picked.
Instead it chooses `η` and `α` to minimize what the requirements stand for, the time a group cannot
commit:

    U(η, α) = (E(D) + α + η + T_E) / MTBF  +  T_E · β(α) / η

The first term is a crash: detected within `E(D) + α + η`, then an election of `T_E`, once per
`MTBF` of the leader's node. The second is a false suspicion: an election for nothing, at most once
a heartbeat taken, so at most once every `η`, each with chance at most `β(α)`. Every input is
measured: the latenesses from the link's heartbeats (§2.8, over its history, §3 item 11),
`T_E` from elections (§2.3), `MTBF` from the membership's failure history. `η` has floors, each
measured (§2.6): the timer granularity `G` (§2.4) and the sender's stability, `η > E[flush] + G`.
At an interval, past the mean `U` is `y/MTBF + c·V/(V + y²)` and a constant, `y = α − μ`,
`c = T_E(1 − u)/η`: falling while `c·2Vy/(V + y²)²`, which rises to its peak at `y = √(V/3)` and
falls after, is past `1/MTBF`, and rising again from where it falls back, one valley, whose floor
is found by bisection on the falling side; the better of it and `α = 0` is the margin. The interval
is searched above its floors by golden section. The configuration is renewed as its estimates renew
(§2.8), as Chen et al.'s adaptive scheme reconfigures.

**A `U` of one or more is no configuration.** By Little's law (Little 1961: the mean number in a
system is its arrival rate times the mean time in it, for any system in a steady state), `U` is the
mean number of elections in progress, crash-caused and mistaken, and so bounds from above the share
of time one is. At one or more it bounds nothing: the evidence says the group may never commit, and
a detector configured there promises nothing at all. So the configurator admits a detector only
below one. The detector in force is the best at the interval the link is at where its `U` is below
one; where it is not, no margin at that interval is a configuration, and the detector in force is
the best over every interval the floors allow, whose interval the receiver asks of the sender and
expects at once (`LinkEstimator::expect_interval`); where even that one's `U` is one or more, there
is none (`Refusal::Unavailable`): the detector in force stays, and the configurator is asked again
once the estimate has renewed. A pair with no detector in force yet is judged by its node's
evidence meanwhile (§2.8, "Judged before its own evidence").

An availability target, where an operator states one, is a check on the result (`U ≤ 1 − A`),
reported when it fails, never a parameter.

### 2.3 Elections

A suspicion starts an election after a randomized delay, so that the followers that suspected
together do not all campaign at once. Ongaro gives the split-vote probability for a
randomization range `W`, `s` servers available of `n` and one-way latency `l`:
`Pr(split) = Pr(D_{c,s} < l)` with `c = s − ⌊n/2⌋ + 1` (dissertation §9.2), and elections needed
are geometric (§9.3). The expected time to a leader is therefore

    T_E(W) = (E[first timeout](W) + vote rounds) / (1 − Pr(split)(W))

which falls and then rises in `W`: a narrow range splits votes, a wide one waits longer for the
first candidate. hyper-raft takes the `W` that minimizes it, with `l` and the vote round (a
broadcast: round trip and flush) measured per link. Ongaro's "10–20× the one-way latency" is a
rule of thumb from the same formula; L-1 computes the optimum on his assumptions and checks it
against his figures before any measured link relies on it.

**The election law** (`crates/hyper-timing/src/election.rs`) is the detector and the span, one
design, with nothing picked between them:
- **The ballot.** From a voter's measured paths to the others: `l` is half the slowest path's mean
  round trip (a round trip is what one clock measures; half of it is a symmetric path's one-way
  delay, the half NTP's offset takes, RFC 5905 §8) plus the mean flush, since a candidate's request
  leaves only once its own term and vote are durable and a member that turns to campaign in that
  time splits the vote as surely as one within the path's delay (L-2, §2.9), and the vote round is the candidate's quorum,
  the `⌊n/2⌋`-th smallest mean round trip, plus the mean flush a voter makes its vote durable in (Raft's
  `votedFor` is persistent, Figure 2; `Flushes`). Means, because `T_E` is an expectation. The span
  is chosen for `s = n − 1`, the voters left when the leader's node crashed, which is the case the
  detector exists for; a group of two, whose survivor is no majority, for `s = n`. No ballot before
  a quorum's paths are measured, and none for a sole voter.
- **The span** `W` is `election_span` on the ballot, searched to within `G`, from the narrowest
  span to `(s + 1) · T_E(W₀)` of a span `W₀` with a finite time (the narrowest, or `(s + 1)` times
  it where every attempt at the narrowest splits), past which `T_E(W) ≥ W / (s + 1)` costs more
  than `W₀`; a fixed widening of `(s + 1)²` there cut the best span off once the vote round passed
  about ten latencies, which the ballot's latency, holding the flush, keeps it below. Its `T_E` is the
  election cost the detector's configurator is charged (`Costs::election`), so `η` and `α` are
  chosen knowing what an election costs this group, and the election waits only as long as that
  choice assumed.
- **The base** is when the follower's detector of the leader's node suspects it: NFD-E trusts the
  sender until the next heartbeat's freshness point, `η + α` past the latest heartbeat (exactly, on
  a link whose delay does not vary: `the_base_lapses_where_the_link_suspects`), for the detector
  in force on the link (`Configuration::current`). A follower silent that long has lost its leader,
  as its detector says; a leader judges its quorum on the same cadence. A crash is detected within
  `E(D) + α + η`.
- **Periods.** A core that counts its owner's periods takes the base and the span rounded up to
  whole periods, so its base never ends before the detector would suspect, and a starved owner
  waits instead of campaigning. An owner whose period is longer than `W` cannot resolve the span
  in periods (one period of jitter; the owners' unsynchronized phases spread their campaigns), so
  the same draw is given in time, uniform on `[0, W)` (`ElectionTiming::delay`), for the core of
  L-2 that campaigns on its detector's suspicion and waits to the owner's `G`. A core whose tick
  counts are fixed when it opens draws its timeout from `[election_tick, 2·election_tick)` ticks,
  one count for both base and span, so its period covers the longer of the two (`TickPace`).
- **The granularity** under every tail (`PathRtt`, `ExchangeRtt`: RFC 9002 §6.2.1's
  `max(4·rttvar, kGranularity)`, whose Appendix A.2 defines `kGranularity` as "Timer granularity.
  This is a system-dependent value" and §6.1.2 recommends 1 ms for it) is the owner's measured
  `G`, passed in. hyper-transport's `exchange_tail` takes it from its caller, and its receive
  windows are tuned under it (`Endpoint::set_granularity`, which hyper-tokio's driver feeds from its
  timer; RFC 9002's 1 ms until the first report).
- **A round's extensions** were capped at `ELECTION_MARGIN`, "so a round never outlasts the
  election timeout it would displace a leader over". The ceiling already bounds a round, so a round
  with that purpose takes the base as its ceiling and the cap goes.
- **What stays.** `REPAIR_ROUND_TRIPS = 2` is a protocol fact, not a tunable: Raft's consistency
  check (§5.3) makes a follower refuse the batch after a lost one rather than buffer it, so the
  repair is that refusal reaching the leader and the resend reaching the follower and its answer the
  leader, and no shorter or longer one exists. The window a leader keeps in flight is what the path
  carries over that repair (`inflight_window`, mantle note 32 R16): `window_budget` is it in whole
  batches for a sender that sends a batch a period, and twice the transport's congestion window for
  one the transport clocks (`docs/raft.md` §3.2). RFC 9002's gains and its `4·rttvar` are the standard's constants, cited.

On the comparison workload (five voters, four WAN paths of 40–58 ms, a 10 ms heartbeat, macOS's
`G` and `T_c`), the law before L-1 gave a base of `10 × tail` and a span of `10 × spread`; the law
now gives the base from the detector and the span from the ballot (`docs/benchmarks.md`,
"hyper-timing against focal-timing and slates' timing", has the values and the costs).

### 2.4 The local clock and the local machine

- **Granularity.** A timed wait ends on the OS's timer, not when asked. `G` is the mean lateness
  of the detector's own waits, measured: the mean because the waits feed queues (the sender's
  schedule, the detector's checks) whose stability and expected delay depend on it (§2.6). It
  floors `η`, `α` and the estimates, as RFC 6298 floors its variance term by `G`. A wait counts
  when the owner began it before its deadline and it ended at or past it, whatever ended it: the
  deadline, or a message or completion that came after it, the stream then polled that late past
  its wake while its owner waited for it (`hyper_liveness::Liveness::on_wait`). A wait that ended
  before its deadline reached nothing, and a wake the owner came to late because its one thread
  was in its own write is the write's lateness, which the sender's floor counts as `E[flush]`, not
  the timer's. Taken from every poll past a wake, `G` was the owners' own stalls: 32–65 ms on macOS
  and 15–76 ms on Linux through the stall `stalled-devices` orders, and 4.8–7.4 s in a run whose
  timer was late by milliseconds (§2.9). Counted only where the deadline ended them, as the trace
  recorder's are (nothing else wakes it), the waits of an owner woken past its wakes by messages
  before its timer fired counted nothing: hyper-durable-e2e's members, asked for reports every few
  hundred microseconds on Linux's 1 ms ticks, went without `G` and refused every heartbeat as
  unmeasured, a group that never formed or a stalled member a peer never suspected (§2.9). `G` is
  never stated below the resolution `r` of the clock the waits are read on, which the owner states:
  a wait read exactly on time was late by less than `r`, and a mean below `r` is lateness the clock
  cannot tell from none. As a plain mean, an owner whose every wait read on time (a simulation, a
  busy-polling owner, a coarse counter) had `G` of zero, which floors nothing, and its detectors
  configured nothing and suspected no one: slates' harness, which wakes its detectors when they
  ask. hyper-tokio's `Clock::resolution` states `r` for the host's monotonic clock: a tick of
  `mach_absolute_time` on macOS (`mach_timebase_info`, 125/3 ns on Apple silicon), a count of
  `QueryPerformanceCounter` on Windows (a second over `QueryPerformanceFrequency`), and on Linux,
  which states no step for its readings (`clock_getres(2)` reports its timers' resolution, a jiffy
  without high-resolution timers, which a wait's lateness does not stay above), a nanosecond, the
  readings' unit. A stop
  of the process or a
  frozen host inside a wait does count: the OS ran nothing then, and the queues the waits feed saw
  the delay; one such wait weighs `1/n` of `n`. Measured on
  2026-10-01 (`docs/benchmarks.md`, "Heartbeat traces"):
  - **macOS 26.4.1** (Apple M5 Max). A user thread's wait ends late by half its length plus about
    10 µs: 1 ms waits 0.51 ms late at the median, 10 ms waits 2.6–5 ms. This is XNU's timer
    coalescing, a leeway of `min(wait >> shift, cap)` (`timer_call_slop`), here with shift 1;
    `taskpolicy -l 0` did not change it. `G` on macOS is therefore not a constant but half the
    wait: 45 µs for the 40 µs waits of a 100 µs heartbeat, 1.6 ms for the 4 ms waits of a 10 ms
    one. Real-time and critical-urgency timers get no leeway (`arm_timer.c`: shift 0, cap 0); the
    detector's thread has to ask for one (§3, item 8).
  - **Linux in Docker Desktop's VM** (linuxkit 6.12.76, aarch64). The kernel is built without
    high-resolution timers (`CONFIG_HZ=1000`, `CONFIG_HIGH_RES_TIMERS` unset; `/proc/timer_list`
    reports a 1 ms resolution), so every wait ends on the next 1 ms tick: `G` = 0.90–0.97 ms. A
    Linux host with high-resolution timers, where the 50 µs default slack bounds the lateness, was
    not available and is not measured.
  - **Windows**: not measured (§3, items 5 and 8). Its waits end on the 15.625 ms clock interrupt
    unless the process asks for finer (`timeBeginPeriod`, per process since Windows 10 2004).
- **Local health.** A detector that wakes late must not blame its peers (Lifeguard). Arrivals are
  stamped by the kernel when the datagram is received (`SO_TIMESTAMPNS` on Linux,
  `SO_TIMESTAMP_MONOTONIC` on macOS, which XNU stamps with `mach_absolute_time()` as UDP input
  queues the datagram, in the kernel's ticks, read at the kernel's rate since a process Rosetta 2
  translates is shown another timebase: docs/runtime.md §5.1), so a heartbeat that arrived before
  its freshness point is fresh however late the process read it; only the send side of a slow node
  looks slow, which is true. The gap
  the stamp removes was measured: between the kernel's stamp and the process's read, macOS
  p99.9 3.8–4.7 ms and up to 101 ms (100 µs heartbeats, load 17–32), p99.9 73 ms and up to
  125 ms at load 41; Linux p99.9 0.09–0.15 ms, up to 22 ms.
- **Local health against the flush proof.** A node whose own log stalls must not blame its peers
  for lateness its disk may share (Lifeguard's local health, carried from the node's wakes to its
  durability): a peer's next heartbeat leaves only once the peer's log made a write durable after
  the latest was due (§2.1), so a stall of a disk two nodes share holds both nodes' heartbeats
  alike. Found by focal's event bus on one machine's disk (2026-10-18): one stall of 584–587 ms in
  every node's log flush in the same second left no heartbeat proved, each node suspected both
  others, and the leader, left no trusted quorum, stepped down and was elected again; and by
  mantle's cluster suite on one ext4 volume (2026-10-20). The rule in force is §2.8's, "A judge whose
  own proof stalls" (`pair::Local::judge`): a first version of it (`pair::Deferred`, 2026-10-18)
  judged a point once any write of the node's was durable after the heartbeat it followed, and gave
  way to it when the two lines of the shared repository met (2026-10-22).

### 2.5 What a test does

A test runs this mechanism and asserts what it promises: every suspicion of a node that was
killed comes within the detection bound the configurator computed for that link; elections end;
nothing answered is lost. It waits on facts — a leader, a term, a commit — and fails when the
mechanism's own stated bound passes without them. It computes no tick and no budget of its own.

### 2.6 What the traces settle

`crates/hyper-timing-trace` records two processes exchanging sequence-numbered heartbeats over UDP
on loopback: the sender's schedule `σ_i = iη`, when it woke and sent, the kernel's receive stamp
and when the receiver read each, and both processes' timed waits (`docs/benchmarks.md`,
"Heartbeat traces", has the runs, the commands and every table). The delay the detector sees is
NFD-E's, `D_i = A_i − σ_i` from the kernel's stamp: the sender's timer lateness, its flush, the
network and the kernel. Seven runs: macOS at 100 µs heartbeats (twice, the second under a parallel
cargo build) and at 50 µs (load 41), macOS with a write and `F_FULLFSYNC` before each heartbeat
at 10 ms (twice, the second loaded), and Linux in Docker at 2 ms with and without `fdatasync`;
five to ten minutes each, 30,000 to 6,000,000 heartbeats, no loss.

**The recording interval and the stability floor.** A sender that wakes and then, in the flush
variant, writes and flushes before each heartbeat is a single server fed every `η`; it reaches a
stationary delay only while its mean service time is below `η` (Lindley 1952). The recorder ran
at the finest interval on the 1-2-5 grid whose measured mean service (timer lateness, plus the
mean write and flush) is below it: 100 µs on macOS (mean lateness 49 µs; at 50 µs and load 41
the mean was 111 µs and 66 % of heartbeats left behind schedule, the delay a random walk with
lag-1 autocorrelation 0.999), 10 ms with `F_FULLFSYNC` (mean write and flush 5.9 ms in the
sweep), 2 ms on Linux (1 ms ticks) with or without `fdatasync` (0.09 ms). The same inequality is
a floor on the detector's `η`: **`η > E[flush] + G`**, measured per node.

**Item 7: mean and variance, not median and MAD, feed Theorem 7.** Cantelli's inequality, and so
Theorem 7, holds for any distribution with the stated mean and variance; it says nothing for a
spread estimated from the body. The traces' delays are heavy-tailed in every run that touches a disk
or a loaded scheduler: `sd / (1.4826·MAD)` is 24 (macOS 100 µs), 24 (loaded), 49 (50 µs at load 41),
13 and 17 (macOS flush, plain and loaded), 22 (Linux flush), and 1.8 only on the idle Linux link;
the mean is 1.2–1.9 times the median, 4 times at load 41. Replaying the configured NFD-E over each
trace (the detector's own rule: at `t ∈ [τ_i, τ_{i+1})` trust iff some `m_j`, `j ≥ i`, has arrived)
and comparing its mistake rate with Theorem 7's bound: every detector configured from mean and
variance kept its bound, in every run; detectors configured from median and MAD broke theirs in
every run with a tail, making mistakes 26 (macOS flush) to 880 (macOS at 50 µs) times more often
than their bound promised (the table in `docs/benchmarks.md`). The late answers are delay the
detector must cover in its accounting: a suspicion during a stall costs an election whether or not
the stall is later called a failure, so it belongs in `U`'s second term, whose bound needs the true
variance. `PathRtt`'s median and MAD stay where the purpose is the opposite, ordering voters (the
election priority), where one stall must not reorder a group; the base and the span now come from
the detector and from means (§2.3, "The election law"). Its window is the shortest whose median one
stall cannot move: a stall shorter than `T_c` (item 6) makes at most `k = max(1, ⌈T_c/p⌉)`
consecutive probes at interval `p` late, and the median of `2k + 1` outvotes `k` (its breakdown
point is one half: Hampel 1971; Rousseeuw and Croux 1993), so three at `p ≥ T_c` and eleven for
macOS's 50 ms at a 10 ms probe. A path that moved is followed in `k + 1` probes, about one
correlation time, as fast as any estimate one stall cannot move.

Its samples are fresh and of one endpoint (focal's audit F44: an estimate with no age, kept across
an endpoint's change under one id, and a sparsely probed path whose window is hours old). Each
sample carries when it came and the generation of the peer's endpoint it measured. A sample of a
new generation starts the window again, as QUIC resets its round-trip estimator on a path it has
validated (RFC 9000 §9.4). A sample older than the window's span at its probe interval,
`(2k + 1)·p`, about two correlation times, the time the window is derived to cover, is dropped as
newer ones come or when the owner asks: it measures a path that may have moved further than the
window can see, cached path state that "could also become invalid over time" (RFC 9040 §8.1). No
constant enters: the span is the window's own. A path probed more sparsely than its interval holds
fewer samples, and its readers see how many and the oldest's age. With fewer than `k + 1` held, one
stall can move its median, so an owner asks a quorum path in that state for fresh probes first. A
path whose samples have all aged out contributes nothing to the election law, as one never probed.

**Item 6: the correlation time, and the rule it gives.** Theorem 7's `β` is a product over the
heartbeats inside the margin, each factor a Cantelli bound: it takes them as independent. In the
traces they are not: a stall delays every heartbeat it covers. The probability that two
heartbeats `k` apart both exceed the 99.9th percentile is 250–1,000 times the square of one's at
`k = 1` in every run, and the extremal index of the exceedances (Ferro and Segers 2003) puts the
mean cluster at 2 (idle Linux) to 1,100 heartbeats. The correlation time `T_c` is measured as the
least spacing from which the replay no longer refutes Theorem 7's product at any margin holding
two or more heartbeats (the trace's 99th to 99.99th percentiles, and margins of 2, 3, 5, 10 and 20
heartbeats; refuted when the 95 % lower limit of the replayed mistake rate exceeds `β`), taken
as the next spacing on the 1-2-5 grid past the last refuted one. Measured: 20 ms on idle Linux,
50 ms on macOS (plain and loaded), 250 ms at 50 µs and load 41, and 200 ms with a flush, macOS
and Linux alike (100 ms refuted; their flushes stall up to 117 ms and 139 ms). Each `T_c` is the
spacing past the longest stall the run saw; a longer run can only raise it. The rule:
**the heartbeats inside a margin are at least `T_c` apart: `η ≥ T_c` whenever `α ≥ η`** (a
margin under one interval holds one heartbeat, a single Cantelli bound, which needs no
independence). The configurator searches with the floors `G` and `E[flush] + G`, and searches
again with `T_c` added when its answer has `α ≥ η` and `η < T_c`. Every configured detector
below kept its bound on replay with this rule; without it, the bound failed at the trace's own
interval on every run. The rule is the product's, and stands for SWIM's probes (§2.7); the
node-pair stream bounds each freshness point by the one heartbeat that ends its gap (§2.2), which
asks no independence, so no `T_c` floors its interval.

**Item 2: NFD-E's window is `n = min(n_G, n_A)` at the configured interval.** The window trades
the expected arrival's error against how fast it follows the link. Two measurements bound it:
- `n_G = ⌈τ_int · V(D) / G²⌉`: the window whose estimate of the mean is within `G`, the timer's
  resolution, which nothing finer can observe. `τ_int` is the integrated autocorrelation time
  (Madras and Sokal 1988), which turns `n` correlated samples into `n / τ_int` independent ones.
- `n_A`: the window at which the Allan deviation of the delay's window means stops falling (Allan
  1966; the first window within the statistical tolerance `1/√(2(K−1))` of the minimum). Past it, a
  longer window averages over a link that has moved. Both are computed on the heartbeats at the
  configured spacing, not the trace's. Measured: 128 on macOS (`n_A` binds; `n_G` 3,219), 256 under
  the cargo build (`n_A`; `n_G` 646), 79 and 64 with `F_FULLFSYNC` (`n_G` 79 under `n_A` 128; `n_A`
  64 under `n_G` 155), 77 with Linux's `fdatasync` (`n_G` under `n_A` 128), and 1 on idle Linux
  (`n_G`: `V(D)` is below `G²`, so one heartbeat already places the mean within the 1 ms tick): 6.4,
  12.8, 15.8, 12.8, 15.4 s and 20 ms of history. On the fine-grained traces the Allan deviation
  rises from the first window to about 50–300 ms, the stall time scale, and falls again past a
  second (macOS 100 µs: 64 µs at two heartbeats, 300 µs at 51 ms, 109 µs at 1.6 s), so a window that
  straddles a stall averages it in; at the configured spacing the stalls are single heartbeats and
  the curve falls.

The estimator (`crates/hyper-timing/src/link.rs`, `LinkEstimator`) computes both online, in bounded
memory and bounded work a heartbeat, and the trace analyser now takes its window from it (a move of
`G` alone, which comes with nearly every heartbeat a detector takes, places the window from the
`n_A` the levels last gave, since only an offset moves them and `G` reaches `n_A` only through the
drift bound's power of two):
- `n_A` from Allan levels at windows `1, 2, 4, …`, each holding its unfinished window's sum and the
  running sum of squared differences of consecutive window means: one step a level a heartbeat. A
  level enters the comparison at seven windows, where its relative uncertainty `1/√(2(K−1))` is
  finer than the fall `1 − 1/√2` a doubling makes for white noise; the analyser had used 16.
- `τ_int` from the same levels: the variance of an `m`-mean is `V·τ_int/m` once `m` is long against
  the correlation (Sokal 1997, §3), and the Allan variance of non-overlapping means is that variance
  less the neighbouring means' covariance, which vanishes there; so `τ̂(m) = m·σ²_A(m)/V` at the
  shortest `m ≥ 6·τ̂(m)`, Madras and Sokal's self-consistent window. The analyser had summed the
  autocorrelation by FFT. The Allan form is one a drift does not inflate.
- `V` is the variance of the prediction errors `A_i − EA_i` over the link's history: what the
  freshness test compares with `α`, `V(D)(1 + 1/n)` for independent delays, and free of the two
  clocks' offset and drift, which `EA` follows and a plain variance of `A_i − iη` would count as
  delay (15 ppm is 54 ms an hour).
- **The window's bound.** `EA` is a mean centred `(n − 1)/2` heartbeats back predicting `(n + 1)/2`
  ahead of it; two clocks within RFC 5905's frequency tolerance `PHI = 15 ppm` (§7.2) drift apart by
  up to `2·PHI·η` a heartbeat, so `EA` lags a drifting pair by up to `PHI·η·(n + 1)`. A lag past `G`
  is a link that moved by more than the timer can observe, which `n_A` exists to stop, so
  `n + 1 ≤ G / (PHI·η)`. With `η ≥ G` (the configurator's floor) no window passes `1/PHI − 1 =
  66,665`. Each link's ring holds `G/(PHI·η) − 1` eight-byte prefix sums, sized when it is built:
  3,333 slots (27 KiB) for Linux's 1 ms tick at 20 ms, 33,333 (267 KiB) for macOS's half-the-wait
  `G` at 50 ms, 533 KiB at most. A pair drifting faster than `PHI` shows it in the Allan deviation,
  and `n_A` binds first. The bound is not loose on the traces: with the receiver's `G` of 45 µs
  measured at 100 µs waits, a 50 ms interval allows 59, under the 128 recorded above for a shared
  clock.
On a 120 s macOS trace at 100 µs recorded with the estimator in place (2026-10-01, load 32–37,
`docs/benchmarks.md`, "The detector's estimator"), the window at 50 ms is 64: `n_A` 64 under
`n_G` 73, which is the drift bound.

**Item 3, in part: first estimates.**
- `E(D)`: NFD-E's estimator over the heartbeats received so far, its window filling to `n`.
- `p_L`: the Jeffreys posterior mean `(k + ½)/(m + 1)` after `k` losses in `m` heartbeats
  (Jeffreys 1946; Brown, Cai and DasGupta 2001): `1/(2(m+1))` before any loss, never zero, so
  Theorem 7's factors stay below one only by what the link has shown. No run lost a heartbeat;
  the estimates were 1.7·10⁻⁷ to 1.7·10⁻⁵.
- `MTBF`: the Jeffreys posterior for a Poisson rate, mean `(k + ½)/T` over the fleet's node
  exposure `T` with `k` failures, so `MTBF = 2T` before the first failure: a fleet that has run
  little is treated as failing as often as its exposure cannot exclude, and detection is fast
  until history says otherwise.
- `V(D)`, in part: the first heartbeats underestimate it badly. Over consecutive blocks of `m`
  heartbeats, the median block's deviation is 1–18 % of the run's on every run with a tail, for `m`
  from 2 to 2,048 (78–83 % on idle Linux from `m = 8`): the variance lives in stalls a short window
  has not yet seen. A link's `V(D)` is therefore the variance over its whole history, not over the
  window. What a short history has not seen is counted, not guessed: for exchangeable delays the
  chance that the next is later than all `m` before it is exactly `1/(m + 1)` whatever their
  distribution (the first record indicator; Rényi 1962), with `m = count / τ_int` independent
  heartbeats. A heartbeat that late is to Theorem 7 as good as lost:
  `Pr(lost or later than x) ≤ p + (1 − p)·V/(V + x²)`, `p = 1 − (1 − p_L)(1 − 1/(m + 1))`, which is
  Theorem 7's factor with `p` for `p_L`. The estimator feeds a probe detector `p` as the loss
  (`LinkEstimator::behaviour`, SWIM's, §2.7), so a young link's margin cannot promise better than
  its history excludes. The node-pair stream's configurator takes the same count over its
  latenesses, `u = 1/(m + 1)` beside Cantelli's factor on the lateness (§2.2), with no loss: a lost
  heartbeat is the next one's lateness. It refuses to configure until it has the evidence `m`
  needs: two latenesses (a variance) and a measured `τ_int` (an Allan level holding Madras and
  Sokal's window), a few dozen heartbeats at the correlation-time floor. What stays open is §3,
  item 3.

**The configurator on the measured inputs.** With `p_L`, `E(D)` and `V(D)` from each trace, the
floors above, `T_E` from `election_span` (three voters, two up, one-way latency the measured mean
send-to-read time, vote round twice that plus the mean flush) and an MTBF of 30 days:

| run (load) | `η` | `α` | detection bound | `T_MR` bound | `U` | window | `T_E` (3, 2 up) | replay |
|---|---|---|---|---|---|---|---|---|
| macOS 100 µs (17–32) | 50 ms | 65.8 ms | 115.9 ms | 8.4 d | 4.5·10⁻⁸ | 128 | 0.38 ms | holds |
| macOS 100 µs, cargo build (22–33) | 50 ms | 64.2 ms | 114.3 ms | 1.1 d | 5.0·10⁻⁸ | 256 | 0.56 ms | holds |
| macOS 50 µs (41–43) | 250 ms | 301.9 ms | 552.3 ms | 2.0 d | 2.2·10⁻⁷ | 64 | 1.85 ms | holds |
| macOS `F_FULLFSYNC`, 10 ms (15–30) | 200 ms | 451.0 ms | 658.0 ms | 49.3 d | 2.6·10⁻⁷ | 79 | 5.67 ms | holds |
| macOS `F_FULLFSYNC`, cargo build (32) | 200 ms | 437.6 ms | 645.1 ms | 2.6 d | 2.7·10⁻⁷ | 64 | 5.29 ms | holds |
| Linux 2 ms (4–6) | 20 ms | 27.9 ms | 48.9 ms | 2.6 d | 2.1·10⁻⁸ | 1 | 0.49 ms | holds |
| Linux `fdatasync`, 2 ms (4–6) | 200 ms | 248.8 ms | 450.2 ms | 1.7 d | 1.8·10⁻⁷ | 77 | 0.69 ms | holds |

"Replay" is the detector run over its own trace: no mistake at these margins on any run. With an
MTBF of an hour the margins are tighter and mistakes happen, still within the bound (macOS
100 µs: one mistake every 566 s replayed against a bound of 110 s; Linux `fdatasync`: 157 s
against 49 s). `T_E` is far below `η` everywhere, so detection, not the election, dominates a
crash's cost. The macOS rows would not shrink much with strict timers (item 8): their floor is
the stalls' correlation time, not the timer's `G`.

### 2.7 SWIM: each member's probes of a peer are that pair's NFD-E detector

`crates/hyper-swim/src/detector.rs`. SWIM (Das, Gupta and Motivala 2002) and Lifeguard (Dadgar,
Phillips and Currey 2018) stay: the probe, the indirect probe through relays, suspicion before
death, infection-style dissemination, the randomized round-robin, the buddy system and local health.
What goes is every number hyper-swim's caller picked: the protocol period (40 ms in the cluster
test), the acknowledgement timeout (half of it), the suspicion window in periods (3), its floor (2),
Lifeguard's confirmations `K` (2) and multiplier cap (2), the dissemination multiplier `λ` (3), the
relay fan-out (every member) and the gossip entries a message carries (8).

**What failed.** CI run 36960011977 (commit 63cb65d, windows-2025): "member 4 saw live member 3 as S
in period 7". A timed wait on Windows ends on the 15.625 ms clock interrupt (`timeBeginPeriod`), so
on a loaded runner a live member's acknowledgement missed a picked 20 ms window. A bigger period
would have moved the threshold, not removed it.

**The stream.** Member `p`'s probes of `q` and `q`'s acknowledgements are a heartbeat stream on
`p`'s own clock: probe `k` sent at `s_k`, answered at `A_k`. NFD-E's delay `A_k − σ_k` is then the
probe's round trip, with `q`'s handling and both hosts' stalls in it and no second clock: `E(D)` is
measured, not only `V(D)`. Each pair has a `LinkEstimator` fed the round trips as heartbeat `k`'s
offset on a schedule at the pair's interval, so everything §2.6 settled holds for it: mean and
variance (item 7), the window `min(n_G, n_A)` (item 2), the loss by Jeffreys and the unseen-delay
chance (item 3). SWIM probes a peer once a round of `m` periods in a fresh permutation (§4.3), so
the spacing varies; NFD-E's offset does not depend on it, and SWIM's own analysis needs only the
average period (§3.1). The pair's interval is the mean round, `η = m·T̄`, with `T̄` the member's
mean period.

**Each period's probe.** The acknowledgement of a probe sent at `s` is due at `s + μ + α`: `μ` the
window's mean round trip, `α` the margin chosen at `η` (below). Unanswered then, the relays are
asked (the relay stage, below). A probe answered by neither suspects its target. The period ends at
the direct deadline, or at the relay stage's end when that was needed: each period is what its probe
needs, which replaces SWIM's "at least three round trips" rule of thumb (§3.1) by the measured
deadlines.

**The relay stage.** A relay asked about a target probes it with its own deadline for it, the span of
the verdict that judges its own probes of the target, and with no answer by then it nacks
(Lifeguard's nack, §IV-A); an answer that comes after still goes back. The asker's stage ends once
every relay it asked has nacked, or once the slowest has its response due: the asker's span for the
relay, which bounds the request's way there and the response's way back and holds the relay's stalls
(they hold its acknowledgements as long), plus the bound the relay stated on its acknowledgements
(`Ack::relay_within_ns`): the longest deadline it holds for a probe of its own of any member but the
asker, which it is never asked about, plus `G`, since it nacks at a wake. Its deadline for a relayed
ping is held within that, and a target it does not hold is given it. A peer that has stated nothing
is not asked, since nothing bounds the wait for it. Lifeguard's asker knows when a relay's nack is due
because every member is configured with the same probe timeout (80 % of it in the paper, all of it in
memberlist), and it waits out the protocol period whatever the nacks say, counting a missing nack
against its own health (`docs/research/swim.md`). Here deadlines are measured per member, so each
states its own; and the stage ends once every relay has judged its leg, since past the relays'
deadlines, as past the direct one, nothing is waited for
(`a_relay_stage_waits_for_the_slowest_relay_s_stated_bound`,
`a_relay_stage_ends_once_every_relay_asked_has_nacked`,
`a_relay_states_and_keeps_its_bound_without_its_pair_with_the_asker`). An answer from the target to
its told probe or a later one, however late and by whatever path, takes back the condemnation pending
on that probe's miss, since it shows the target alive after it
(`a_told_probe_s_late_answer_takes_back_its_pending_condemnation`); before, only a timely answer or a
refutation did. Forms rejected, each measured:
- The stage timed by the slowest relay's span plus the asker's own span for the target judged the
  relay's leg by the asker's measure of its direct path, which a target whose direct path is lost
  keeps from before. slates at load 100 asked 37 times about a member it reached only by relay; every
  relayed answer came, two after their periods, and each was a suspicion and then a condemnation of
  a live member (2026-10-10). A peer answering only through relays 150 to 160 ms away was condemned
  655 ms in (`a_peer_answering_only_through_a_slow_relay_is_never_condemned`), and in the simulation
  a member reachable only through a relay on a 100 ms path was held dead on all 16 seeds
  (`a_member_reachable_only_through_a_slow_relay_is_never_condemned`).
- RFC 6298's timer over the relayed exchanges (slates' `RelayTimer`, and this crate's first form of
  the stage with nacks): relays are asked only when a probe goes unanswered, so on a network that
  answers every probe the timer takes no observation (RFC 8961 (2)(b)) and rests at its cold second
  (RFC 8961 (1)) for good, in every period bound and in every window drawn from one. No anti-entropy
  exchange began within 1,000 periods of 1 ms round trips, and slates' least bound would have read
  that second in every period against its 900 ms budget. slates measured the cold case too: at 400 ms
  relayed round trips, a condemnation before the first sample.
- A bound over every pair stated a relay's span for the asker back to the asker: with two near
  members and one 200 ms away, the far member's detection bound was 4,585 ms, where without its own
  pair it is 3,147 ms (4,601 ms before relays stated bounds; 16 seeds of the simulation's all-far
  shape).
- The latest lateness the relay had seen, in the place of `G`, states a stall for good: a member
  stopped until it was condemned stated up to 31 ms where `G` gives 4 ms, and the longest bound the
  others stated went from 606 to 725 ms (16 seeds).

An owner keeps the probes it relays per asker and target until the target answers. Keyed by target
alone, in this crate's simulated and real-socket harnesses, a second asker's request about a target
took the first's place, and the first, owed a nack, waited out its whole stage: a stopped member's
condemnation took 357 steps against 119 (seed 11). slates' member plane keeps them per target and
asker.

**The margin.** `α` minimizes `U` (§2.2) at the pair's interval, with:
- a false suspicion costing the time until it is refuted: the member's next probe of the peer
  carries it (the buddy system) and its answer carries the refutation, `η + μ`;
- a false condemnation costing what the owner's response to a death costs it, `C`, which the owner
  states (`Detector::set_condemnation_cost`; slates': a retirement and the takeovers it starts). A
  live peer is condemned only when a probe and the one before both miss, which Fréchet's bound puts
  at the lesser of their two bounds (below), so each probe is charged `(η + μ + C)·β`. Priced as a
  suspicion's refutation alone, the margin ignored what acting on a death costs, and a verdict whose
  bound was 0.713 promised a condemnation of a live peer at most as unlikely (slates, 2026-10-10);
- the MTBF from the member's `Exposure` fold, the node time it watched and the deaths that stood,
  seeded with the fleet's history by the owner (Jeffreys' `2T` before the first failure). A death
  stands once its record outlives its window (below) unrefuted, and counts once, its member and
  incarnation naming it. Counted when adopted, as the first form did, a false condemnation shortened
  the MTBF, and a shorter MTBF buys smaller margins and so more false condemnations (slates,
  2026-10-10); in the simulation each member that condemned a member stopped and then refuting
  counted it a failure (`a_refuted_death_is_no_failure`, `a_death_counts_once_it_stands`). A member
  that crashed and came back within the window goes uncounted too, the cost of telling a refutation
  from a restart without the owner's word;
- the floor `G` (§2.4, measured), the search's resolution;
- any margin. A pair's probes never overlap: a judged period runs to its probe's deadline, and the
  pair's next probe is sent after the period ends, so the bound on a live peer's probe missing is
  one factor at any margin, `β = p + (1 − p)·V/(V + α²)`, Theorem 7's with one probe fresh and
  Cantelli's inequality on the round trip's lateness past its mean, needing no independence between
  probes. The margin is the per-arrival configurator's (§2.2, `arrival_detector_at`), the round
  trip's lateness from its mean and the loss in place of the unseen share. The first form held the
  margin under `η − G` to keep Theorem 7's product to that one factor, with `η` the round of the
  member's mean period so far: early on, measurement periods a round trip long drew `η` down, and
  the cap held slates' verdict at `α` = 125 µs (`η` about 500 µs, `G` 375 µs on macOS), a bound of
  0.713 in force until a window of samples renewed it, while two condemnations of a live member
  passed under it. Without the cap, an hourly fleet's first verdict in the simulation takes a 37.9
  ms margin where the cap held it at 1.49 ms (`a_verdict_s_margin_reaches_past_its_interval_where_unavailability_falls`;
  `a_verdict_s_margin_is_not_held_under_its_interval`, `a_stated_condemnation_cost_widens_the_margin`).
  hyper-liveness's node-pair stream had left the same cap for the same reason (§2.8).

`β` is the configured bound on a live peer missing a probe's deadline; the member reports `Σβ` over
its judged probes as the expected number of suspicions of a live peer it allows.

**Indirect probes** are not counted in that bound. Their paths share the target's host and its
stalls, which the traces found dominate, so they are not independent of the direct one, and the
bound holds whatever they add. Their number: the fewest relays whose paths together fail no more
often than the direct probe did. A relayed probe is two round trips, so with the configured loss `p`
one fails with `1 − (1 − p)²`, and `k` relays are asked where `(1 − (1 − p)²)^k ≤ p` (two for any
loss below 0.38, where `p(2 − p)² ≤ 1`), nearest the target in Vivaldi coordinates.

**The coordinates** (`crates/hyper-swim/src/coordinates.rs`, `docs/research/swim.md`) rank those
relays: the predicted round trip between two peers is the distance between their learned coordinates.
The engine is Dabek, Cox, Kaashoek and Morris's (SIGCOMM 2004) as the paper gives it: Fig. 3's update
whole, `w = e_i/(e_i + e_j)`, the sample's relative error `|‖x_i − x_j‖ − rtt|/rtt`, the error a
moving average of those with weight `c_e·w`, and the step `c_c·w` along the unit vector, in §5.4's
height vectors, two dimensions and a height, the height moving inside the step. `c_c = 0.25` is
§4.1's. `c_e`, which neither Dabek nor Ledlie, Gardner and Seltzer give, is `2/(m + 1)`: the estimate
tracks the node's error over its links, which SWIM samples once each a round of `m` probes, and that
weight's moving average has the variance of an `m`-sample mean. The engine it replaced (hyperscale's,
copied) folded the error in seconds into an estimate documented and floored as a relative one, so on a
LAN every node's error sat at its floor of 0.05, 50 ms, and the confidence weights did nothing; it had
eight dimensions against §5.2's finding that extra dimensions past three add nothing, a separate share
of each step for the height, an adjustment term with its smoothing and an uncommented ±1 s clamp, and a
gravity that multiplied every coordinate by 0.99 an update. There is no gravity: Ledlie's
`G = (‖x_i‖/ρ)² × u(x_i)` is a dimensionless magnitude applied as a displacement in milliseconds, the
unit its paper measured in, so no `ρ`, derived from a measured diameter or otherwise, makes it
unit-free; and drift, a rigid motion of every coordinate, leaves every prediction between coordinates
refreshed each round unchanged, which are the only predictions the engine makes. A sample's error is
floored at the nanosecond a round trip is measured in, which keeps the estimate positive, and a height
at it, which keeps the height positive (§5.4). Two fresh nodes at the origin separate along `u(0)`,
drawn at random from each node's own seeded stream. A peer's coordinate that is not a number, or has
a negative height or error, is not learned and moves nothing, and a sample that would leave the
coordinate infinite or not a number (a peer's point so far out that the distance overflows) is not
taken.

**Death.** A suspected peer is told by the member's next probe of it, which carries the suspicion
(Lifeguard's buddy system); if that probe too goes unanswered, the peer is condemned at the next
answer the member has from another member. Lifeguard found that "an episode of slow message
processing at a given member is likely to impact multiple of its interactions" (§IV) and counted
independent suspicions as evidence the local member processes messages in time; an answer from
another member is that evidence, measured on the member's own round trips. A member whose own
network has failed suspects everyone and condemns nobody. So a member of a two-member view never
condemns: the one other member is the suspect, there is no third to answer, and a lone survivor
cannot tell its peer's death from its own network's failure, the case local health exists for; each
side of a partition of two would otherwise condemn the other. An owner that must act on a death in
a pair takes the evidence from outside the detector, a quorum or its supervisor's word that the
process ended. Gossiped suspicions are hints: only a member's own probes condemn. A suspicion re-adopted at a newer incarnation keeps the probes that
already told the peer and its pending condemnation: they carried a suspicion and went unanswered all
the same, and resetting them had a crashed member told again from the start. Any answer from a peer,
even one too late to be measured, is evidence of its life when it arrives. A member with nobody
alive or suspected left in its view probes the members it holds dead, and each ping tells its target
so, as a suspicion is told: the member is likelier the one cut off than everyone else dead, and a
live target refutes in its answer. Without it, members that had condemned one another under a
one-CPU throttle, each holding the rest dead, never sent again (found in the Linux runs,
`docs/benchmarks.md`). The bound on condemning a live peer at a probe is the bound on it and the
previous probe both missing, the lesser of the two (Fréchet's bound, which needs no independence).
Not their product: a pair's probes are a few periods apart, inside the stalls' correlation time of
§2.6 (20 to 250 ms), and a short history's `τ_int` of one has not yet seen a stall; the product,
taken where `τ_int` was one, was refuted twice in three hundred runs at one CPU. This replaces the
suspicion window, its floor, `K`, the confirmation curve and the multiplier cap. A witnessed
extension (§S13 of mantle note 32) grants one more told probe, the base window's worth.

**The detection bound** the member states has two parts. To the condemnation pending, with `m` the
members its view holds besides itself (no round is larger): a peer's next probe is at most `2m − 1`
periods after its last answer (§4.3), unanswered it suspects, and the told probe starts at most as
far again, and its own period resolves it: `2(2m − 1) + 1` periods. A period is at most the longest
the member has run or, where longer, what an unanswered probe's deadlines allow: its target's span
`μ + α`, then its relay stage, to the latest any relay it could ask has its response due (its span
for the relay plus the bound the relay stated), plus the latest the member has woken past a wake it
asked; the period in
progress, and how late the member is now for the wake it asked, count as measured. Then the wait for
an answer from another member, the evidence that the member's own network works, which nothing
bounds in advance (a member truly cut off waits for ever, by design): the member measures it and
adds it. Earlier forms failed under load and are recorded so they are not tried again: the longest
period run so far (one macOS run in a hundred: early on every period had been answered, and the
first unanswered one, waiting on its relays, was longer than any yet), and one more period for the
answer from another member (four Linux runs in four hundred under a CPU throttle, where the next
probes missed too); periods already ended only (seven runs in three hundred at one CPU, where a
throttle's freeze of some 40 ms was inside the period still running when the death was noted); and
the current round's size for `m` (a member that had condemned another, falsely, under the throttle
ran rounds of one, while the victim's last probe had been in a round of three). Every probe is
judged (below), so the member states the bound from its first period; the span it is drawn from is
the longest of the verdicts judging the pairs it probes now, its timers' included, and the periods
already run count by their own lengths (`a_member_states_its_bound_from_its_first_period`). A
longest span kept for good instead would hold a second-long first timer in every bound and window
long after every pair had configured; and the first form counted only configured verdicts, so a
period a timer judged could run past the bound before any such period had run. The longest spans,
and the slowest relay's due, are kept as each pair's judgement changes (an answer, a timer's
expiry, a liveness, a stated relay bound, and for the pairs they decide the pool's verdict and
`G`), and taken again from every pair only after one that held an extreme shrank: judged afresh at
every period's start, a period at 256 members took eight times `main`'s (`docs/benchmarks.md`). A
relay stage set past what its period's start allowed, a relay having restated a longer bound since,
counts as set. Stating a bound while
probes judged nothing was the last form to fail before every probe was: with the directed gossip
below, three runs in 2,000 noted a death 0.2 to 2.2 ms past a bound of 2.3 to 3.3 ms, a live member
falsely condemned in the run's first milliseconds and adopted by gossip at a member whose probes then
judged nothing.

**The owner's detection budget** (slates' A-125). A judged period ended at its probe's deadline,
which tracks the round trip, so an idle member probed at its round trip's pace: in slates' two-member
fleet on loopback each member sent about 10,000 pings in 6 s. SWIM sets the protocol period for load
and bounds it below by the round trip (§3.1); memberlist probes once a second on a LAN, every 5 s on a
WAN (`docs/research/swim.md`). The owner states its detection budget `D` (`Detector::new`), the
longest it may take this member to declare a dead member: Chen, Toueg and Aguilera's requirement
`T_D^U`, here a statement of the owner's. A dead member is declared within `2(2m − 1) + 1` periods of
its last answer (above), so a judged period lasts at least `D/(2(2m − 1) + 1)`, `m` the members a
round probes, and an idle member probes no faster than detection within `D` needs. The probe's
deadline and its relay request are unchanged: only an end that would come sooner waits for the
floor. Where every period's deadlines fit within it, the declaration to pending is within `D`; a
period whose deadlines run past the floor is as long as they are, and the stated bound counts it.
A period a pair's timer judges is not floored: it ends at its answer, as the samples its pair's
estimator is still gathering need, and flooring such periods left a lone peer unsuspected 9 s into
its silence in slates' runs. A budget of zero
leaves every period at its probe's deadline. In the unit test three near peers answering in about
1 ms drew 138 probes in one 900 ms budget without the floor and at most 12 with it
(`an_idle_member_probes_no_faster_than_its_detection_budget_needs`); in the simulation each member's
probe judged at the floor is followed by its next no sooner than the floor, on every seed
(`a_member_under_a_detection_budget_probes_no_faster_than_its_floor`: 1.8 ms after it before);
slates measured pings fall from 10,264 to 134 a member in 6 s.

An owner whose budget follows its own measurements re-derives it as they change (slates: its failover
objective less the council's window for confirming a death) and sets it
(`Detector::set_detection_budget`). A period is floored by the budget in force as it starts: one
resting keeps its rest, and the next takes the new floor
(`a_new_detection_budget_floors_the_next_period_and_a_resting_one_keeps_its_rest`). The member also
states the least budget its deadlines support (`Detector::least_detection_bound`): the detection bound
with every period at what an unanswered probe's deadlines allow, its direct span and its relay stage
plus its lateness, not at the lengths the floor stretched its periods to. A budget below it cannot be
kept on this network, which the owner can report; at it, a judged period's floor is exactly the
longest an unanswered period runs
(`the_least_detection_bound_is_the_bound_the_deadlines_allow_without_the_floor`). slates runs at the
larger of the two. The relay bounds it is drawn from are what each peer last stated, so it settles
within a round of every pair being judged.

**Before a pair's own estimator configures.** A pair's estimator refuses until it has two prediction
errors and a measured `τ_int` (`Refusal::TooFewHeartbeats`, `CorrelationUnmeasured`). Until then its
probes are judged by the member's pool where the pool's span covers the pair: one more
`LinkEstimator`, fed the round trips of the pairs on its path (below), its sequence the member's
probe count so an unanswered probe to anyone is a loss. The pool is the candidate of §3, item 3 (the
stalls are the host's); its verdict is renewed when a probe needs it, and a renewal the estimator
refuses leaves the verdict in force, as `LinkEstimator::configure` leaves its margin: a stall can make
`τ_int` unmeasured again, and the first form, which dropped the verdict then, left a probe of a
crashed member unjudged (one Linux run in three hundred at one CPU).

Every other probe is judged by its pair's own retransmission timer, RFC 6298's as written over the
pair's round trips (`Rto`, `timer_verdict`; 2026-10-10):
- before any round trip of the pair, the initial second (§2.1; RFC 8961 requirement (1), "In the
  absence of any knowledge about the latency of a path, the initial RTO MUST be conservatively set
  to no less than 1 second"), all of it margin;
- after, `SRTT + max(G, 4·RTTVAR)` (§2.2, §2.3), every round trip taken, a late answer's too: its
  nonce names the probe it answers, so it is no ambiguous sample (§3; RFC 8961 (2)(d));
- at least §2.4's second until the pool has measured the host's stalls, which a timer over a few of
  the pair's round trips has not seen (§3, item 3); from then the pool's margin floors the variance
  term as `G` does, and the second goes (RFC 8961 lifts §2.4's minimum from a timer whose observations
  cover its path; the far-link runs measured no condemnation of a live member with the pool's margin
  as the floor);
- doubled at each probe that goes unanswered (§5.5), per pair, as a connection's timer backs off, up
  to the 60 s §2.5 allows as a cap, and recomputed at the next round trip taken;
- the handshake that keyed the pair, where its owner gives one (`Detector::join_measured`), is the
  timer's first round trip, as TCP's handshake is; no estimator takes it, since it is not a probe.

A timer-judged probe's period ends at its answer, or at its deadline unanswered, and then it is
judged as any probe is: its relays are asked, and with no answer by theirs it suspects. Its period
also wakes at its expected arrival, the timer's smoothed round trip past its send, where its answer
is not in by then: the wake measures the member's lateness `G`, which every estimator needs before it
takes a sample, and which a member whose answers all came before their deadlines would never
otherwise measure.

This replaced three earlier forms. The first held probes as measurement only until the pool or the
pair configured, a period ending at its answer or its expected arrival and judging nothing, so
completeness hung on an estimator configuring, which nothing promised: a pair silent from the start
feeds the pool nothing (a two-member view whose one peer died early, a member whose every peer did),
and an estimator refuses while a host's stalls keep its round trips correlated. slates' member at
load 80 had a pair refuse at 141 samples and its pool at 5, and the peer, silent, was judged by
nothing for 4,000 periods (2026-10-10; `a_peer_silent_before_any_estimate_configures_is_suspected`,
alive after 600 s simulated before; `a_member_whose_peers_all_die_early_suspects_them` in
`tests/sim.rs`). A second form, slates' patch for that, judged a pair only while the pool had no
verdict and only once the pair had been silent for the timeout: a fallback beside the unjudged phase,
which paid the timeout twice, and which the owner ruled out (no fallbacks, only the correct rule in
every state). The third, upstream's far-link rules, judged a pair the pool did not fit at `3R` from
its latest round trip and a pair with no evidence at a first-contact second: both are this timer,
the first after one round trip without its smoothing, the second before any. What the measurement
phase learned stays in the timer: a probe's answer is measured however late, so round trips that
lengthen past the outstanding records no longer leave a member probing at a stale pace with nothing
measured (a member 43,557 periods into a cluster run, condemned 95 times;
`a_pair_s_estimators_follow_round_trips_that_lengthen`); and a lost probe ends at its timer's
deadline and its relays', never on another member being heard from, which left members whose probes
were all lost at once waiting on one another for ever (a throttled container's burst at two CPUs;
slates' daemons dropping the datagrams queued at a re-key, 4 runs of 6;
`a_lost_probe_is_judged_at_its_pair_s_timer`,
`a_first_probe_is_judged_at_the_initial_second_and_its_pair_backs_off`, and in the simulated cluster
`members_whose_first_probes_are_all_lost_probe_again`).

**A pair the pool does not fit.** The pool's verdict suits the paths the member mostly probes. For a pair much farther away, it is wrong until that pair's own estimator configures. Found by slates on two networks 100 ms apart: a far member's pool, fed by its same-side peers' 1 ms round trips, put each crossing probe's deadline 1.9 to 2.7 ms after its send on a 200 ms path. Each far member condemned each live near member 76 to 115 times in 30 s, from the first second to the last. Every answer arrived after its probe's record had been reused (three a peer, above), so the pair never took a sample and never configured.

The rule:

- A pair with no verdict of its own is **not covered** by the pool (`covered`) while its latest round trip is past the pool's span `μ + α`: its latest answer's, however late; a reused record's bound (below); before any answer, the handshake that keyed its session (`join_measured`).
- Its latest evidence decides, both ways (2026-10-10). The first form marked a pair a misfit for good at its first answer past the span or after its record was reused. On a loaded host one stall did that to a near pair: slates' fleet at load 80 had both of a member's pairs marked so before its pool configured, so nothing fed the pool, which refused at 5 round trips, and a peer that then went silent was judged by nothing for 4,000 periods. Now a pair one stall made late is the pool's to judge again from its next answer in time, and a pair whose path lengthens leaves the pool's judgment at its first late answer (`a_pair_one_stall_made_late_feeds_the_pool_again`; `a_pool_fed_by_pairs_a_stall_made_late_configures` in `tests/sim.rs`: before, a member both of whose peers stalled 20 ms once had no pool 70 s on).
- An answer no reuse explains moves nothing: an owner's own ping answered on the plane (slates' lease renewals, nonces from 2⁶³) or an expired relay record's is evidence of life only. Before 2026-10-09 any unexplained answer marked its pair, and an owner's renewals kept slates' pools from ever being fed (3 of 11 warm-restart runs; `an_answer_no_probe_explains_moves_nothing_and_a_silent_peer_is_suspected`).
- The pool is configured, if due, **before** the handshake is compared with it. Comparing first read no verdict on the probe that configured the pool, and that probe was judged by the pool; on slates' harness a near member was condemned in 5 of 40 runs.
- A pair the pool does not cover is never judged by it. Until its own estimator configures it is judged by its own timer (above), the pool's margin flooring the timer's variance term: the host's own stalls (§2.6) are in every pair's round trip, near or far. Each peer keeps the latest record a later probe wrote over while it was unanswered (`Peer::reused`): an answer to it is timed exactly, and taken by the timer; an answer to an earlier probe, sent before it since nonces only increase, has at least that record's age, a lower bound, which is the pair's latest round trip for coverage. The member's probe loss, Jeffreys' posterior mean over the probes the pool has seen (half before any), sizes the relays an unanswered timer-judged probe asks.

**What `mistake = 1` means.** Theorem 7's bound `(V + p·α²)/(V + α²)` needs the pair's own delay variance `V`, which a timer over a few round trips has not measured. So a timer's verdict claims no bound, and the allowance it adds is the whole probe. The condemnation rule does not change:

- an unanswered timer-judged probe suspects its target, as any judged probe does;
- the next probe, which carries the suspicion, going unanswered past any extension makes the condemnation pending;
- the pending condemnation is confirmed by an answer from another member (§2.7, above).

So a member that never answers is condemned after two unanswered timer-judged probes and the pending wait, the same count as for a configured pair. Only the deadline that decides "unanswered" differs, and the told probe's timer has backed off once.

**The bound for a member that never answered.** `detection_bound` counts from the peer's last answer. A member killed before any survivor heard from it has no last answer: every survivor's time to hold it dead is counted from the kill instead, on each survivor's own clock, and must be within the bound that survivor stated plus its measured pending wait. Counting from the kill is the stricter choice, since the last answer can only come before it.

**Why a timer-judged probe's period ends at its answer.** A configured verdict's period ends at its deadline, so the pair is probed at its interval `η`. An answered timer-judged probe instead ends its period at the answer. Waiting out `3R` on every answered far probe lengthened the member's periods past the interval its pairs' estimators were built at. Their samples stopped counting, and pairs near and far stopped configuring: the kill case on slates' harness failed 33 of 40 runs that way, and passes 40 of 40 with the period ending at the answer. An unanswered timer-judged probe runs to its deadline and is judged.

**The pool is fed only by pairs on its path.** A pair is **far** (`far`) when its latest round trip is past RFC 6298's timeout of the pool's round trip `R_p`, `3R_p` (§2.2's rule for a path with one measured round trip): the mean of the round trips the pool holds, and before it holds one the least round trip the member measured exactly. A far pair's round trips belong to another path, so they are not the pool's evidence (`on_ack`). Each sample is judged by the evidence before it: a stall on a pair whose path is the pool's is the host's, which the pool is there to see (§2.6), and is taken. The pool's mean, not its span, sets the line: a margin grows with the MTBF (above), and an hourly fleet's span passes 37 ms within its first verdict, which a span-drawn line would let a far path past. The first form fed the pool with every pair's answers. A far member's pool then mixed its 200 ms crossings with its 0.4 ms same-side round trips, and its mean rose to 75–100 ms. That verdict judged the member's same-side probes, and a judged probe's period runs to its deadline, so the member's mean period grew from 18–54 ms to 95–167 ms. Every pair then sampled at about half the rate (far samples by 30 s: 615 against 1,480 on seed 0), and far pairs took 116–281 s to configure. Fed only by the pairs it fits, the pool keeps the member's own side's paths: far pairs configure in 33–155 s and a far member's death is detected in 0.55–3.54 s (tables below).

**When it ends.** The pair leaves its timer's judgment at the probe after its own estimator first configures: `judging` returns the pair's own verdict whenever it has one. `Detector::verdict` reports the same rule, and `PeerReport::judge` which judge it is. `no_live_member_is_condemned_across_a_lossless_far_link` (`tests/sim.rs`) checks that every far pair was judged by its timer and, by the end, by its own verdict.

**Measured** (`tests/sim.rs`, seeds 0 to 15 and the stale-pool seeds, each through the run-twice check):

Three trees, the same harness and seeds (each row one seed's run; `never` = not within four times the
branch's most steps):

| tree | false condemnations / min (30 s) | far kill detected | all-far kill detected | far pairs configured |
|---|---|---|---|---|
| `756bfaa` (before the branch) | 0 to 214 (a lower bound: most runs spent the step budget inside the 30 s) | never | 59 to 493 ms, past the stated bound | never |
| `f129a55` (misfit pairs measured, not judged) | 0 | 0.36 to 2.05 s | never | 30 to 123 s |
| this branch, the pool fed by every pair | 0 | 1.25 to 5.03 s | 2.45 to 4.07 s | 116 to 281 s |
| this branch, the pool fed by the pairs it fits | 0 | 0.55 to 3.54 s | 2.45 to 4.07 s | 33 to 155 s |

The per-seed rows are in `docs/benchmarks.md`. On `756bfaa` the all-far kill is detected fast only
because the far pair is judged by the near pool's 2 ms deadline: the same deadline condemns live far
members, and the detection overran the bound the detector stated.

**A peer with no evidence of its path** (no handshake round trip, never answered: one learned by gossip
before it was spoken to, or re-learned after it was forgotten) is judged by its timer's initial
second (above): no span covers a path nothing has measured. Its first answer, measured or bounded by
a reused record, is the pair's latest round trip, and the pool's judgment follows once its span
covers it. Judged by the pool instead, a live far peer was suspected, condemned and forgotten before
its first 200 ms answer could return (`a_peer_joined_without_a_round_trip_is_not_suspected_before_its_first_answer`,
failing first). Requiring a measured round trip at `join` instead would refuse every member a node
learns by gossip before it has spoken to it. The cost falls on a peer that never answers: each
unanswered judged probe waits out its direct deadline and then its relay stage, whose relays, no
better informed of a peer just learned, hold their own initial second for it within the bounds they
state; and the told probe's timer has backed off once (§5.5), so its first detection moves by at most
`I + I` and `2I + 2I`, six initial timeouts
(`a_near_peer_joined_without_a_round_trip_is_condemned_at_most_six_initial_timeouts_later`).

Open: until a far pair configures, the far member's own detection of it runs at its timer's deadline,
so a far member's death is held later than a configured pair would hold it; and configuration itself
is paced by the far pairs' one sample a round, minutes on this topology.

**The member's own lateness** (Lifeguard's local health) is measured, not multiplied:
- every wake it asked for and got late is a sample of `G` ([`Lateness`]), which floors `α`, never
  below the resolution of the clock its owner reads (`Detector::new`, §2.4);
- its delay in reading acknowledgements is in the round trips it measures, so a slow member's own
  `V(D)` and `α` grow with it;
- a probe is resolved when the member wakes, with every acknowledgement delivered by then, so a
  member that wakes late does not blame its peers for its own lateness (a kernel receive stamp,
  §2.4, removes the read delay where the caller has one).
Lifeguard's multiplier (`S = 8`, "chosen by trying combinations") and hyper-swim's own lag in
whole periods are gone.

**Dissemination.** SWIM §4.1: after `λ·ln n` periods of infection-style dissemination at most
`n^{−((2−4/n)λ−2)}` members are uninfected in expectation, which is below one member once `λ > n/(n
− 2)`. Each update is piggybacked the least whole number of times past `n·ln n/(n − 2)`: 3 at four
members, 6 at 256. With two members every message reaches the only other one. The logarithm is
computed in fixed point, so every host gets the same budget. A message carries the gossip that fits
its datagram beside the largest message, an acknowledgement with its coordinate
(`codec::gossip_capacity`): 63 entries at QUIC's 1,200-byte minimum (60 while the coordinate carried
eight dimensions and an adjustment).

**Memory.** Each peer's estimator holds a ring of `G/(PHI·η) − 1` sums at the pair's interval `η =
m·T̄` (§2.6, the drift bound), so a member's rings together hold about `G/(PHI·T̄)` whatever its
membership, and the pool as many again: at most `2/PHI` slots (1.1 MB) when `T̄` is at its floor
`G`. Each estimator is boxed, so the fields a period reads stay together. A period allocates nothing
once each peer has answered once (`docs/benchmarks.md`, "hyper-swim").

**The view's bound, and the dead forgotten** (`docs/research/swim.md`). The view held every member
gossip named and never forgot one: a fleet's churn and any peer's gossip grew every member's view,
its peers' estimators, coordinates and gossip reports without bound. Now:
- the view holds at most the members the owner's placement says this node can know, itself
  included (`Detector::new`'s `members`), and refuses an update about one more, typed (`Full`) and
  counted (`Detector::refused`); every map keyed by a member holds only members the view holds;
- a dead member's record is kept while gossip of it from before its death can still arrive, and then
  forgotten with everything held of it. That gossip, at an incarnation at or below the death's, would
  otherwise add the member back: probed, suspected and condemned again, and passed to members that
  forgot it too. A report from before the death survives only at members the death has not reached,
  one pending report a member being replaced by the death; by SWIM §4.1 the death reaches all but
  `n^{−((2−4/n)λ−2)}` in expectation, below one, within `λ ln n` periods of its first adoption, and an
  earlier report's own epidemic ends within as many of its start. So the record is kept the
  dissemination budget `T` (the largest this member's reports have had) times the longest a period of
  this member lasts, the period the detection bound uses, past this member's adoption: a peer slowed
  by its own host is slow in this member's round trips to it too, which that period covers. What is
  left is the expected straggler fraction: a straggler's stale update adds the member back, and this
  member's own probes condemn it again within its bound. memberlist keeps a dead node 30 s, a chosen
  number, and adds any node an alive message names;
- a record past its window makes room for a newcomer at once; a member with nobody alive or suspected
  left keeps its dead, which are the members it probes;
- a death of a member the view does not hold changes nothing: there is no state of it to override.
  With anti-entropy (below) the rule is needed: a member past its window took a death back from one
  still inside its own as a newcomer's, restarting its window, and pushed it on in turn, so a record
  went round the members for as long as any held it, as Demers et al.'s death certificates do when
  each site's threshold starts at its own receipt (§2); a certificate older than the time to reach
  every site is one whose obsolete copies are unlikely anywhere (§2.1), which is the window's
  premise (`an_exchange_does_not_bring_back_a_forgotten_record`);
- the detection bound counts the most members the view has held at once, not the members it holds:
  a member forgotten since was in the rounds before.

**A refutation a rumor missed.** A refutation is an update like any other, gossiped `T` times by
each member that adopts it and then dropped, and a rumor can end known to some members and not all
(Demers et al. 1987, §1.4–§1.5; `docs/research/swim.md`): a member it missed holds the refuted
member dead, past the record's window forgets it, and probes it no more. The cluster test found it
three times in 1,119 runs (`docs/benchmarks.md`, "The cluster test"). Lifeguard's buddy system
(§IV-C) makes a probe of a suspected member carry the suspicion whatever the rumor's budget, so the
suspect hears it at the first probe. Now:
- a probe also carries the prober's own state, alive at its incarnation
  (`Detector::ping_gossip_into`), so a member a refutation missed hears it from the refuted
  member's next probe: the refuted member holds it alive and probes it every round, held dead or
  forgotten by it as it is;
- an answer carries the answering member's suspicion or death of the prober
  (`Detector::ack_gossip_into`), so a member held dead at the incarnation it died at, which never
  heard so, is told by the answer to its probe, since nobody probes the dead; it refutes, and its
  next probe revives it there;
- the two take their room in a message's gossip before the ordinary batch does, which is drained
  only into the room left, so no rumor is counted sent that was not: one entry on every probe, and
  one on an answer only to a member held suspected or dead.

Between two members that probe each other these two entries reconcile the two states that concern
them. Two live members that each hold the other dead, both refutations missed, probe neither each
other nor anyone about each other; Demers et al. back a rumor up with anti-entropy for this, each
site resolving every difference with another chosen at random (§1.5), and memberlist exchanges its
whole state with one member every 30 s, a chosen number.

**Anti-entropy.** Each member reconciles its whole view with one other, push and pull, once a
dissemination window (`Detector::sync_into`, `Detector::on_sync`):
- **Why the window.** A rumor is sent on its adopter's next `T` messages, at least one a period, so
  past `W = T` of the member's longest periods (the window its dead records are kept for) after its
  last adoption it reaches nobody new, and a member it missed then never hears it by rumor. For a
  rumor sent a fixed count, Demers et al.'s relationship between traffic and residue (§1.4,
  `s = e^{−m}` with `m = T(1 − s)` sent a member) gives the fraction it misses: `s = e^{−T(1−s)}`,
  6.0 % at the five-member cluster's `T = 3`, 0.09 % at `T = 7`, a thousand members'. An exchange
  each `W` is anti-entropy at the rumor's own pace.
- **With whom.** The next partner of a shuffled cycle of the members it holds alive, rebuilt when it
  runs out, as the probe order is: over a cycle of `m` exchanges, `m` the members it holds alive,
  it exchanges with each.
- **What.** The exchange opens with the digest of the view (`Membership::digest`): the wrapping
  sum, over every member it holds, of SplitMix64's output function (Steele, Lea and Flood 2014)
  applied to the member, its incarnation and its liveness in turn, kept as the view changes, so
  two views of the same states have the same digest whatever order they changed in, and two that
  differ in any have the same with odds of one in 2⁶⁴. "Only if the checksums disagree do the sites
  compare their entire databases" (Demers et al., §1.3): a partner whose digest is the same answers
  nothing; one whose digest differs answers with its view, and the opener answers that with its
  own. A view goes in id order, every member it holds, alive, suspected or dead inside its
  record's window, its own state included, in chunks of what a datagram holds beside a bare chunk
  (`SwimMessage::Sync`), each entry applied as gossip is. A member owes one push at a time: a pull
  from another while it owes one is refused and counted (`Detector::pulls_refused`), and one
  opening is let go before the next, so the exchanges hold a cursor, an opening and a cycle no
  larger than the view, and allocate nothing once grown.
- **How long a split lasts.** A member a rumor missed learns the update at its first exchange with a
  member that holds it, which each partner does unless the rumor missed it too: the split outlasts
  the rumor's window by more than `k` windows with probability at most `s^k`, and by one in
  expectation `1/(1 − s)`. Deterministically, it ends within one cycle, `W + m·W` past the rumor's
  last adoption, when the rumor reached any member it holds alive, and within two when only the
  update's origin holds it, whose own cycle carries it to every member it holds alive first.
- **What it costs.** Views that agree exchange one opening of 30 bytes a member a window; views
  that differ, `⌈n/r⌉` datagrams each way, `r` the entries a chunk holds (66 in a 1,200-byte
  datagram). A first form pushed whole views at every exchange, `2⌈n/r⌉/T` datagrams a period
  beside the two a member sends probing, and its period cost 7.5 entries a member a period at 64
  members and 25 at 256; with the digest, none in a quiet cluster, and 5.1 and 16.4 where a member
  refutes a suspicion every period (`docs/benchmarks.md`). A stale alive state an exchange carries
  can add back a dead member already forgotten, as a late rumor could (above): it is probed and
  condemned again within the detection bound, the cost probes, not safety.

Both change what the wire carries: a probe and an answer carry entries of the existing gossip
encoding, which a receiver of the earlier form applies as any gossip, and the exchanges a new
message, `Sync`, with its own golden vector (`docs/research/swim.md`, "The wire, and its
argument"). No consumer runs hyper-swim yet, so the wire changed in place.

**What the cluster test asserts** (`crates/hyper-swim/tests/cluster.rs`, §2.5). Five member
processes run the detector as the library configures it, in two phases. The supervisor waits on
facts: every member judging every peer by a configured verdict (the pair's own, or the pool's while
the pair's estimator refuses), then it kills one; every survivor holding it dead; then every surviving
pair judged by its own estimator, then it kills another; every survivor holding that one dead too.
Each survivor holds each victim dead within the bound its detector stated, measured on the member's
clock from the victim's last answer: the death that stands, since a member notes every death it
comes to hold and a live member falsely condemned and alive again dies afresh. A first form noted
only the first, which could be such a false death, held before the member's probes judged
anything. The first kill comes within a few hundred milliseconds of the
start, when most pairs are judged by the pools, and the test had only it: three local runs ended with
none of the twelve pairs judged by its own estimator, so the end-to-end test never killed under a
pair's own detector. The second phase is that kill; it is a longer run, which waits for the pairs' own
evidence rather than a duration. Each wait goes on while the members move toward its fact, as
hyper-liveness's process test does: a pair's judgement, its own configuration and the round trips it
takes toward it, a victim's state in each survivor's view. Once a quiet period passes with nothing
moving, the longest detection bound a live member states and never less than RFC 6298's one-second
retransmission timeout, the wait fails with every member's last line: every step a wait waits on is
stated within one probe spacing and two periods of the one before, and the bound spans two spacings
and a period. A pair that takes more round trips without its own configuration than any window of
its estimator holds (`WINDOW_LIMIT`) fails the wait at once, so a throttle that keeps a pair's round
trips too correlated for `τ_int` to be measured no longer holds it for as long as that lasts; so does
a member whose output ends, its process exited, unless the supervisor killed it. Before, a wait ended
only on its fact, and nothing but CI's job limit bounded one that never came. A peer a member forgot
after its death reports as forgotten, and a member keeps what its detector reported of each peer
across the peer's being forgotten and adopted again.

Every suspicion and condemnation it checks exactly, from the members' own records, against the
detector's rule. A probe states its deadline as it is sent (`Ping::due_ns`), and a poll what the
member's own probes found, each finding with its evidence (`Detector::findings`: a suspicion, a
condemnation made pending, a condemnation). Each member records every probe it sends with that
deadline and whether it carried its suspicion of the target, every relay it asks, every answer and
nack it hands its detector, direct or relayed, every ping it answers, and every finding, in the order
it made them; and it relays as an owner does, its relayed ping carrying its own deadline for the
target and a nack sent when that passes unanswered. A suspicion, or a condemnation made pending,
traces to its probe: sent when and to whom the finding says, with the deadline it states; its period
ended no earlier than that deadline nor, where relays were asked (at or past it, for that target,
none of them the target), than the relays' deadline, unless every relay asked had nacked, and then
no earlier than the last nack; no answer, direct or relayed, handed to the detector between the
probe and the end; and a pending one's probe carried the suspicion. Then the answer that missed it
is found: handed over after the end, late, or never, lost, the target's record saying whether the
ping reached it. A condemnation traces to the pending one it follows, ended when it says, with no
answer from its target to the told probe or a later one handed over since, and to the probe of
another member answered before it, and every count a member reports equals its record's
findings at every line it writes. Theorem 7's allowance, `Σβ` over the judged probes of live
members, is printed beside their counts, a report: it bounds an expectation, and a run's count is
what the rule found, not a draw. Two forms before asserted the count: within `Σβ` (twelve runs in
a hundred failed at one CPU while the series kept far inside it), then refuting `Σβ` only when the
count's 95 % Poisson lower limit passed it, a test that fails by chance; the owner's rule
(2026-10-03) is that no test passes or fails by chance. A member whose supervisor is gone ends when
its report cannot be written.

**Measured** (`docs/benchmarks.md`, "hyper-swim"): on loopback a period is 0.1–1 ms, `μ` 60–100 µs
and `α` growing from about 0.3 ms with the MTBF; a period costs no allocation and less time than
slates' at every point; 2,000 runs of the one-kill cluster test on macOS and on Linux at one, two and
four CPUs with busy loops beside them all passed, detection a median 4 ms on macOS and 16–18 ms in
Docker's VM after the victim's last answer; of the two-phase form on macOS, 300 runs with two
failing and 819 traced with one, each on a refutation a rumor missed; with probes stating their
sender, three forms of 1,000 each, 1,000, 999 and 998 passing, no split, the three failures each
the first victim held dead past a bound its member's unjudged probes could not keep (above); and
with the split closed, the soak: 2,000 runs on macOS and 500, 655 and 638 on Linux at one, two and
four CPUs with busy loops, every one passing, no split and no overshoot; and with every finding
traced, 2,000 runs on macOS and 454, 475 and 468 on Linux at one, two and four CPUs under ambient
load, every one passing, every answer a live member's probe missed late and none lost. Open: §3, item 1
governs the probe rate too: the owner's detection budget floors a judged period, but nothing yet
prices a probe, and as the MTBF grows the margins and so the periods grow with it; two members cannot condemn each
other, as neither can tell its own failure from the other's; a pair far from the member's others is
judged by its timer until it configures ("A pair the pool does not fit", above); the
allowance is loose while a history is
young (§3, item 3); and views that differ are pushed whole, so under heavy churn the exchanges
carry `2⌈n/r⌉` datagrams a member a window, where digests of ranges of the view would push only
the ranges that differ.

### 2.8 The node-pair stream (L-3)

`crates/hyper-liveness`, sans-io: §2.1's one stream per pair of nodes that share a group, shared by
every group they share, each heartbeat proving a recent durable flush, each pair judged by §2.2's
NFD-E detector.

**Where it lives, and why a crate of its own.** The heartbeat is a message on the sealed datagram
plane (`hyper-datagram`), which escapes QUIC's congestion window (RFC 9221 §5) so a heartbeat never
waits behind bulk; not on `hyper-transport`'s streams for that reason. Not in `hyper-datagram`
either: the plane seals, authenticates and replays-checks opaque messages for Raft control, SWIM
and this alike, and slates uses it without consensus groups; putting a detector in it would tie the
seal to `hyper-timing` and to the shell's flush evidence. Not in `hyper-timing`, which holds the
laws and estimators both detectors use and no wire or per-peer protocol state. Not in `hyper-swim`:
a SWIM member probes a random peer each period and measures a round trip on its own clock, its
acknowledgements unflushed, with indirect probes, gossip and the membership's suspicion and death;
this stream is one-way, scheduled, flushed, per pair of consensus nodes, and its consumers are the
core (L-2) and the shell. What the two share is in `hyper-timing` and both use it: the estimator
(`LinkEstimator`), the configurator (`qos`: the stream's bound per arrival, SWIM's probes'
Theorem 7 product, §2.2), the timer fold (`Wakes`, moved out of hyper-swim for this) and the MTBF
fold (`Exposure`). The wire is the crate's own (`codec.rs`, one plane message, its first byte `KIND`), so an
owner multiplexing the plane tells it apart; the kernel stamps come from the owner's socket
(hyper-tokio's `PlaneSocket`, §2.4; slates' runtime its own).

**The stream.** A node sends each peer heartbeat `k` due at `σ_k = σ_{k−1} + η`, carrying its run
(a count raised at every start, below), `k`, `η`, its stability floor `E[flush] + G`, the interval it asks of the peer, its send
time and lateness past `σ_k`, and the flush proof. A sender behind its schedule sends the latest
heartbeat due; those it skipped are never sent, and the receiver takes them as that heartbeat's
lateness, the stall's delay (§2.2; `PairReport::skipped` counts them).
- **The interval** is the receiver's: its configurator's best (`Configuration::best`), asked in its
  own heartbeats (Chen et al.'s adaptive scheme), never below the sender's floor, nor, while its node's
  evidence judges the link and its margin at the link's interval promises nothing, below the best
  interval that evidence gives ("Judged before its own evidence"). Where the floor binds
  (before the receiver asks, or past what it asked) the interval is the floor, followed up at once
  and down once the flushes the floor is the mean of have doubled since it last gave the interval:
  an interval below the floor is unstable (Lindley 1952), and a mean over a growing history is as
  stale as it is uncertain once the history has doubled (`docs/research/timing.md`, "When to renew
  an estimate's configuration"), so the interval moves down at most once a doubling. Followed down
  at every sample, a mean that moved with each one started the receiver's estimator again at every
  move (`LinkEstimator::retime`), which kept a link whose flushes stalled now and then unconfigured
  for thousands of heartbeats (§2.9). Never followed down, the interval kept a new log's first
  flushes: on a windows-2025 runner with three of `tests/processes.rs`'s tests at once (diag run
  38317208076, round 6 of 10), the members' first flushes took 0.7 to 3.1 s and their floors then
  fell to 33 to 118 ms, but their links stayed at 0.65 to 2.2 s, measured `τ_int` there for 38 to
  193 s, and moved up from there for their evidence (to 4.5, 5.0 and 9.4 s): the slowest links of
  two tests configured after 357 and 561 s, and one link of the third had not when it was stopped
  at 720 s, where every pair of the other nine rounds configured in 4 to 30 s. A change within `G`,
  the configurator's resolution, is none.
  Bootstrap: the first heartbeat waits on the first flush, whose time is the first `E[flush]`; the
  first wait for a wake that the owner reports measures `G` (§2.4).
- **The interval the evidence needs** (`T_c`, measured online: §2.6 item 6 left it open). The
  estimator configures only once it has measured `τ_int` (§2.6, item 3), at Madras and Sokal's
  self-consistent window `m ≥ 6·τ̂(m)` among Allan levels of at least seven windows; heartbeats so
  correlated at their interval that no level the history holds reaches that window are refused
  (`Refusal::CorrelationUnmeasured`), and the link waits at its interval for a longer level, judged
  by its node's evidence meanwhile ("Judged before its own evidence"). A correlation of `τ_int`
  heartbeats is measured once a level of `6·τ_int` has its seven windows, about `42·T_c` of time at
  any interval, `T_c = η·τ_int`: a longer interval sends fewer heartbeats for the same evidence and
  gets it no sooner. It once asked a longer interval instead, the one the longest qualified level said
  its heartbeats would be independent at, and each move started the levels again. A stall's burst
  inside the first level read as a correlation of the whole history: on a windows-2025 runner a link
  at 874 ms took 56 heartbeats with one six-second burst among them (8 heartbeats 80 to 820 ms late,
  the rest 1 to 20 ms), moved to 4.8 s, there met bursts of 15 to 35 s and moved to 9.4 s, where no
  heartbeat was late by more than 17 ms, and its next 56 heartbeats would have taken 9 minutes (diag
  run 38317208076, round 6; replayed through the estimator, a stalled-disk link's moves 2,175 →
  2,991 → 4,513 ms recur exactly, each at its 56th heartbeat). In the simulation's worlds (4 worlds,
  32 seeds, 384 links each, `tests/sim.rs`'s `measure_evidence_moves` on branch
  `burst-evidence-arms`), waiting configured every link as moving did, at the same median (0.78,
  2.0, 0.30 and 2.3 s), and its slowest sooner: 1.9 s against 5.1 s on macOS, 1.4 s against 5.7 s
  on Linux, 8.5 s against 24.5 s on Windows, 6.3 s against 6.3 s with macOS's log busy, where 138
  of its links had moved; mistakes against the allowance as before (85 of 604 against 90 of 609 on
  macOS, 0 on Windows), and no link unresolved. On an AR(1) delay of correlation time 199 ms with
  heartbeats at 1 ms, 64 seeds configure at that interval within 63 to 1,201 heartbeats, 1.2 s at
  the most, where moved they took up to 576 heartbeats at intervals up to 1.26 s (`link::tests`).
  The record law the unseen share uses counts the window's arrivals in `τ_int`'s units; under
  clustered lateness the chance that the next heartbeat is a record depends on how a cluster rises
  (1/n for a max-autoregressive chain whatever its extremal index, near `1/(θn)` for clusters that
  climb to their peak), so `τ_int` stays its count: the measured `T_c` is the evidence's floor and
  nothing else, and the margin's bound asks no independence of the heartbeats it holds (§2.2).
- **A moved interval.** A receiver that asks for a longer interval expects the next heartbeat that
  much later (`LinkEstimator::expect_interval`): until a heartbeat at the new interval comes, each
  freshness point is put back by the difference, and the stated bound counts it. Before, the
  freshness point at the old spacing passed before the first heartbeat at the new one came, and the
  receiver suspected its peer for having done as asked (in `crates/hyper-durable/tests/liveness.rs`,
  seed 56: a 2 ms margin against a 73 ms move, a false suspicion and an election in an idle group).
- **The flush proof** (§2.1; CockroachDB's store liveness). A heartbeat leaves only once a write on
  the sender's log became durable after the previous heartbeat to that peer was due and is newer
  than the one the previous heartbeat carried. The owner reports every durable completion
  (`on_durable`, `Write::Log` for the shell's, the log's completions of `docs/durable.md` §8); when
  none came in time the stream asks for one (`Output::flush`, a liveness write the owner makes on
  its log device) and sends on its completion. A heartbeat carries the sender's count of durable
  writes and the age of the latest; the receiver takes it only if the count moved and the age is at
  most `late + η`, so the flush came after the previous heartbeat was due. A node whose disk stalls
  stops heartbeating and is suspected as a crashed one is; a sender that heartbeats without
  flushing is not trusted either (`Refusal::Unproven`). Idle, a node makes at most one liveness
  write per smallest interval among its pairs, shared by every pair; a node whose groups write makes
  none.
- **A peer that has said nothing** (2026-10-24, found by mantle). Before the receiver has chosen, a
  stream sends at its floor, and to a peer from which nothing ever came it stayed there, asking a
  flush for each heartbeat, for as long as the peer said nothing. A founder of mantle's three-node
  cell started alone (`mantle init` with every port 0, so it knew no peer's address), on fedora's NVMe
  at a floor of 80 to 115 µs, made 225,000 to 248,000 write calls every two seconds at 132% of a core,
  and a node restarted into a cell before it learned where its peers listened wrote 82 MB/s for thirty
  minutes. RFC 8085 §3.1.3 (BCP 145) bounds such a sender: one that "cannot maintain an RTT estimate
  for a destination, because the destination does not send return traffic" "SHOULD NOT send more than
  one UDP datagram every 3 seconds", and one with too few datagrams for an estimate "MAY use a
  predetermined transmission interval that is exponentially backed off". A stream to a peer from which
  no heartbeat has come so backs off (`Pair::backed_off`): its interval, the one the floor and the
  peer's ask give, doubles at each heartbeat sent (RFC 6298 §5.5's back-off) up to 3 s, never below
  the floor, which a floor past 3 s keeps. The flushes follow, a liveness write asked only for a
  heartbeat due. Its peers may hear it while it hears them not (mantle's roll: a founder started again
  at a new port is sent to at its old one until its peers are told), and they judge it by the
  heartbeats whose gaps it doubles. Each heartbeat states the gap before it, and the stream doubles
  that stated gap, never below its floor, so a heartbeat that echoes nothing, its sender having taken
  none of the receiver's, tells the receiver to expect twice the gap next (`unanswered_next`), the
  floor read where it rose. Doubled from the floor unannounced, each doubling came a whole gap past
  the receiver's freshness point: a node restarted deaf was suspected by both live peers at every
  doubling, 49 to 91 suspicions a world in 8 seeds of 8 over 10 s, where the same node at its floor
  drew 0 to 2, each a late heartbeat of its own (a restart mantle's roll test makes; its own failure
  there was its watch's, mantle `411ec501`). The peer's first heartbeat taken ends it: the next
  heartbeat is due at once, numbered next and starting the schedule anew at the floor's interval, so a
  send late on its flush is late by as much and skips no slot, and the stream sends at its floor from
  then on, since the peer judges this node from its own start (stated as its spacing from the one
  before, an answer to a peer heard 10 µs after a heartbeat went skipped 50 slots on a 500 µs flush).
  The stream starts at its floor, not at the 1 s RFC 8085's first case recommends as an initial
  interval: its first heartbeats are a receiver's evidence at the sender's stable rate, and the ramp
  passes a second within `log2(1 s / floor)` heartbeats, about 2 s of the stream's time. A peer heard
  once and then silent keeps the interval it asked, which a receiver chose; a suspected peer's stream
  does not back off, since a peer alive but unheard would see this node's heartbeats slow with no
  echo-less heartbeat to tell it so. Tests (`tests/sim.rs`):
  `a_node_whose_peers_never_answer_backs_off_to_a_heartbeat_every_three_seconds` (a node of three
  alone a minute in the four worlds: at `54d7106` 6,879 heartbeats to a peer in macOS's world, each at
  the floor, against at most 31 now, the stream's liveness writes no more than its heartbeats) and
  `a_peer_heard_at_last_is_answered_at_once_and_its_stream_backs_off_no_more` (answered 2,354 ms after
  the peer's first heartbeat with the back-off and no answer at once, within a poll's and a flush's
  lateness with it);
  `pair::tests::a_stream_never_heard_backs_off_to_three_seconds_and_answers_its_peer_at_once` states
  the schedule exactly, the answer numbered next with no slot skipped; and
  `a_restarted_node_that_hears_no_peer_is_not_suspected_for_its_back_off` (a node of three restarted
  deaf for 10 s in the four worlds: no suspicion of it is of a heartbeat not yet due by its schedule,
  where with the doubling unannounced macOS's first seed had one 190 ms before it).
- **A run that has taken none of this node's heartbeats** (2026-10-24, found by mantle). The interval a
  peer asks of this node's stream is its detector's choice from that stream's heartbeats, and a peer
  that started again asks nothing until its new run's link has evidence: a stream taking that went
  to its floor, a flush a heartbeat, which a restart heard at once makes a few seconds' warm-up (in
  this simulation's macOS and Linux worlds the surviving nodes' liveness writes rise from 11–30 a
  second to 80–240 for about five seconds, and the run configures). mantle's roll restarts a founder
  at a new port, which its peers send to at its old one until they are told, so the new run's
  heartbeats reached them asking nothing while it heard none of theirs, and their streams to it ran at
  their floors, sending where no one listened, for as long as that lasted: 40 to 200 liveness writes
  a second on its busy CI runners against 1 to 2, on the host whose lateness makes the detectors'
  mistakes. Such a run's heartbeats echo nothing, its sender having taken none of the receiver's, and
  its ask is taken only once one echoes (`Pair::keep_said`): until then the stream keeps the interval
  it was at, which the run's previous ask gave. It is no back-off, whose doublings a peer that takes
  this node's heartbeats would not expect (the echo-less heartbeat is the doubling's only notice, and
  the back-off's own heartbeats echo the peer's), and a stream that changes no gap changes nothing
  its peer foresees; once the run takes a heartbeat and echoes it, its ask is taken and the warm-up
  runs as before. A first run's stream starts with no ask, at its floor, as before. Measured with
  the simulation at `dd764a0` and `313ada8` alike, the rise is the restart's: a peer only stopped
  leaves its peers' streams at the interval it asked, their writes as they were. Test:
  `a_restarted_runs_ask_is_taken_once_it_has_taken_a_heartbeat` (the third node of three restarted
  deaf for 20 s in the four worlds, 8 seeds each: each other node's heartbeats to it keep their
  interval and number at most the deaf time over it and two, its liveness writes at most its
  heartbeats and one, and once heard every pair configures with no suspicion by the restarted node of
  a heartbeat its sender did not yet have due; red at `313ada8`, whose hyper-liveness is `af01c51`'s,
  macOS's first seed sending 2,159 heartbeats 6.97 ms apart where its stream had been at 110 ms).
- **A stream keeps its schedule without hearing its peer.** A heartbeat sent whose next slot is
  already due asks at once for the flush that proves the next (`Liveness::poll`), and its completion
  polls the stream. Its next slot is due already where the interval fell while the stream was
  behind: the slot sent is the latest due at the old interval, and the next is one new interval
  past it. The poll asked no wake for a slot at or before its own time, so the stream was polled
  again only by what else came, a peer's heartbeat; a node that heard none sent nothing more, for
  ever (`a_node_that_hears_no_peer_keeps_its_streams_on_schedule`: a node deafened after up to 64 of
  its heartbeats, its streams never behind by more than a timer's lateness, a freeze and a write the
  run drew, over 256 seeds of four worlds; red on `1b85eaf` at macOS's seed 6, 21 ms behind past
  19; found by a node deafened before its evidence in the simulation, Linux's seed 175 of 256,
  sixteen heartbeats a peer and then none). A node that hears its peers was polled by their heartbeats and sent the slot late by as
  long, which its peer took as lateness: over 256 seeds of `live_peers_...`, its suspicions of live
  peers fell from 436 to 425 at the same allowance (4,182.9, 4,181.5).
- **A judge whose own proof stalls** (`pair::Local::judge`, `Liveness::own_proof`). The flush proof
  makes every stream wait on its sender's device, so where nodes share a device a stall of it stops
  every stream at once, and each judge, its own stream stopped as well, would suspect every peer
  by a proof it could not produce itself: mantle's cluster suite, its nodes on one ext4 volume (one
  journal, whose commit every file's fsync waits on), pinned to four CPUs on Linux, saw every
  all-pairs burst of suspicions line up with every node's flushes stalled at once (polls on time,
  last heartbeats sent on time, nothing arriving for 145 to 186 ms against bounds of 150 to 186 ms,
  while nodes' flushes had been in flight 165 to 302 ms), and its A/B of `79eb22b` against `1b85eaf`
  counted 11 and 12 liveness stalls and 24 and 17 leader changes in ten rounds each, all of that
  cause. Lifeguard (Dadgar, Phillips and Currey, "Lifeguard: Local Health Awareness for More Accurate
  Failure Detection", DSN 2018) found SWIM's false positives came from members too slow themselves
  to process their probes in time, and made a member less hasty to suspect while its own local
  health is poor; here a judge's own health is its device, which the proof it holds its peers to
  measures directly. The rule, at a freshness point that has passed, the peer expected a margin
  before it:
  - while the judge's own proof is outstanding (its stream wanted one, from the poll that first did,
    and no write of its own has completed since), it waits, and asks no wake, since the completion
    polls; the owner is shown the pair trusted to the point that passed, as before the rule (shown
    `Trust::Unconfigured`, a pair's state before its first margin, a judged link read as unjudged:
    `flushes_stalled_together_...` asserts none is);
  - once that proof comes, a wait at least as long as the margin, which ended after the peer was
    expected, gives the peer the margin again from its end, since the peer's stream resumes no
    sooner; the suspicion states that point, and its bound grows by the stall, as `latest_wake`
    states the owner's own lateness (§2.7). A shorter wait proves nothing past its end;
  - a judge that has made nothing durable since the point, and has no proof outstanding, waits for
    its next completion and judges on it: what it judges by is its own device's progress since the
    peer was due. It asks no write for it: its stream asks one within its sending interval, and its
    log's come as they come, so the rule adds no I/O of its own (a probe write asked at every
    passed point kept a liveness write queued nearly always while peers' heartbeats came slowly,
    ahead of the log's on a device whose writes took seconds). A completion after the expected arrival but before the point does not prove it,
    since a shared journal can stall after it with the peer's flush, asked earlier, still in it.
  - a point once held later is held there and no further (`Pair::held`), whatever the judge's own
    device does after: restated at every wait, a judge whose every write was slower than the margin
    held each point past its next wait and suspected a dead peer never, its writes completing all the
    while (`a_judge_whose_writes_are_all_slow_still_suspects_a_dead_peer`, writes of 351 ms against
    freshnesses of 176 ms: no suspicion in 3.5 s; mantle's pinned suite at `1ccd38d`, a leader whose
    flushes took 182 to 208 ms logging no suspicion of a dead follower in 4 s). A hold is so bounded
    by one wait of the judge's own and the margin.
  Costs. A crashed peer is detected late by up to one of the judge's own stalls and the margin, and
  by one of its sending intervals and a flush where it had made nothing durable since the point (over
  256 seeds of `a_peer_dead_before_...` the median time to notice a death rose 3 to 17 ms, the most
  on macOS from 1,097 to 1,575 ms, one seed; its bound now adds the judge's sending interval).
  A node whose disk stalls for good never suspects anyone, which is safe: its own stream stops, its
  peers suspect it as a crashed node, and it cannot lead, its log writes never completing. Over 256
  seeds of `live_peers_...` the suspicions of live peers fell from 425 to 388 at the same allowance
  (4,181.5 and 4,203.4). Tests (`tests/sim.rs`, the simulation's `disk_held_until`, which holds every
  flush of a node, in flight or new, as a journal does):
  `flushes_stalled_together_as_on_a_shared_volume_are_no_ones_failure` (every node's flushes held
  three freshnesses: no suspicion during it; on `79eb22b` node 1 suspected both peers, 131 and 319
  ms into an 822 ms stall), `a_peer_whose_flushes_stall_alone_is_suspected_as_before`, and
  `a_node_whose_disk_stalls_for_good_suspects_no_one_and_is_suspected` (on `79eb22b` the stalled node
  suspected both peers silent while it was), `a_judge_whose_writes_are_all_slow_still_suspects_a_dead_peer`
  (within one write and two freshnesses of the kill); `tests/processes.rs`'s stalled member holds no
  suspicion of the killed one. The trace of every suspicion (`support/record.rs`) restates its rule
  with the node's own proof recorded at each call: a point may pass untold, or be told later, only
  where the call shows that proof outstanding or ended since the peer was heard, or nothing durable
  since the point.
- **Judged apart from the disk** (kiln's CP-T2.2, `Liveness::set_disk_apart`, off by default). The
  flush proof makes a node whose disk stalls look crashed, and so a leader whose disk alone stalls
  loses its lead though its process runs and its followers' disks are a majority: in hyper-durable's
  liveness harness (`tests/liveness.rs`, `survey_of_stalls`) a 2 s stall of the leader's disk alone
  spends a term in 8 of 8 seeds, both followers suspecting it within their freshness (59 to 88 ms).
  An owner may judge each peer's process apart from its disk instead: a heartbeat leaves when it is
  due whatever a flush is doing, carrying the durable count and, as its flush age, the age of the
  node's oldest write not yet durable, zero when none (`Liveness::on_pending`, the owner telling
  the stream what waits on its log); it asks no flush of its own for it, where a heartbeat's slot
  in which nothing became durable once asked a probe, a flush an interval on an idle node (Focal's
  5a); a receiver takes one whether or not the count moved; and a freshness point that passed is
  judged at the point, whatever the judge's own durability, so the own-proof rule above has
  nothing to hold. Only a node's silence is then a failure. The node judges its own disk slow once
  its oldest write not yet durable has waited past its flushes' tail and the widest freshness its
  detectors hold, and caught up once that wait is back under its smoothed flush or nothing waits: a
  disk with nothing to do is no slow one. Its floor, `E[flush] + G`, is the mean of its flushes
  within their tail as each came: its heartbeats wait on none, and a stall's flush, past the tail,
  measures nothing one costs (with it, the flush that ended a 13 s stall of a lightly loaded
  group's every disk raised its floors from 2 to 262 to 308 ms, their links' intervals past the
  freshness their peers held them to, and each suspected the others). What its disk owes is the
  owner's to bound: a leader hands the lead on by the patience's law, its backlog about to fill the
  room its budget has left (hyper-durable's `Replica::disk_fill`, `docs/durable.md` §4.2), and one
  that leads on its followers' disks meanwhile answers on them (`Config::apply_unpersisted`). Every
  node of a group runs so, or none, and the heartbeat says which (flags bit 2). A heartbeat of the
  other mode is refused for its disk (`Refusal::OtherMode`), and the owner is told as a peer's mode
  turns other and back (`Change::ModeDiffers`, `Change::ModeAgrees`). Its sender is judged apart
  from its disk while it speaks that mode, by its heartbeats' arrivals and round trips alone, which
  feed the node's pool and its evidence as any do, so a node alone in its mode judges from them. So
  a mixed group, as in a rolling restart's window (`docs/durable.md` §4.2), is a typed refusal,
  never a misjudgment of a disk, and a dead process of either mode is suspected (Focal's condition
  1; before it, a node not in the mode refused its peers' unproven heartbeats as `Unproven` and
  suspected them). In the harness, in such a group, a 2 s stall of the leader's disk alone started
  no election over 10,000 seeds, every publish offered in it answered by the leader within 5.2 ms on
  a majority's disks (`judged_apart_ten_thousand_stalls_...`); a stall of every node's disk at once
  and of each in turn spends no term; and a killed node is suspected within its stated bound as
  before (`judged_apart_a_killed_peer_...`, `judged_apart_the_shell_..._fails_over_...`). The cost
  is the flush proof's: a node whose disk stops for good is not suspected for it, only handed around
  by its own patience, once its backlog would fill its room.
- **The receiver** feeds each heartbeat to the pair's `LinkEstimator` at the sender's interval (a
  new interval or a new run re-anchors it; a restarted peer's heartbeats are numbered on from its
  last run's, so the link's history, the hosts' and the path's, stays and the peer is judged at
  once). It judges the peer at the arrival first, so a freshness point that passed before a
  heartbeat came is a suspicion in whatever order the owner feeds messages and polls. Each
  heartbeat taken has its lateness past the expected arrival the freshness point in force was set
  from (§2.2; none for a peer's first, nor for the first of a new run, whose gap was its absence),
  kept over the link's history (§3, item 11). Configured through `LinkEstimator::configure`, which
  runs `qos::configure_arrivals` on those latenesses at intervals above the receiver's measured `G` and
  the sender's advertised floor, any margin admitted, the bound one Cantelli factor on a lateness,
  which assumes no independence: the detector in force is the best at the link's interval where
  its `U` is below one and the best over the intervals otherwise, and there is none where that
  one's `U` is one or more (§2.2, `Refusal::Unavailable`). Theorem 7's product, which a first form
  allowed past the link's own `τ_int·η`, broke its allowance under a one-CPU throttle in most runs
  (`docs/benchmarks.md`, "hyper-liveness"): its factors took the heartbeats in a margin as
  independent, which a stall makes them not; the per-arrival bound asks it of none. `Costs
  { election: T_E from the owner (set_election, the election law's span over the groups the pair
  shares), mtbf: the Jeffreys posterior over the node time the pairs watched and the restarts and
  abandoned suspicions seen, seeded with the fleet's history }`.
- **Renewal once a configuration is as stale as its estimates are uncertain.** The configurator
  runs when never configured, when the peer moved to the interval asked, and when the latenesses
  have doubled since it last ran (`LinkEstimator::reconfigure_due`); a configurator that found no
  availability (`Refusal::Unavailable`) is asked again on the same schedule. The doubling is
  derived, not picked: every input is estimated over the link's whole history (the latenesses'
  moments and their unseen share, `τ_int`'s levels, the exposure the MTBF is), and an estimate
  over `n` arrivals, with the one over the first `n_k` nested in it, has moved since by a variance
  `σ²(1/n_k − 1/n)` while its own variance is `σ²/n` (`σ²` per arrival, `τ_int` the same factor
  in both). The two meet at `n = 2n_k`. Renewed sooner, a configuration follows moves smaller than
  the estimates' own error; later, it lags the evidence by more than that error. The rule asks nothing of the delays' distribution, which a heavy tail
  makes hard to estimate (a rule on an estimated standard error would need the errors' fourth
  moment). Measured against the alternatives (`docs/benchmarks.md`, "The renewal schedule"):
  hyper-swim's once a window, half a window (the same rule for an estimate over a sliding window,
  where the move after `m` new heartbeats has variance `2mσ²/n²` against `σ²/n`, `m = n/2`), and
  Chen, Toueg and Aguilera's continuous re-estimation (§6), every heartbeat. In the simulation's
  macOS world they configured 15, 24 and 45 times a thousand heartbeats against the doubling's
  11 and moved the link's interval 23, 24 and 28 times against its 22, each move restarting the
  evidence at the new interval; they cost up to half again a heartbeat, allocated nothing either
  way, and detected and erred alike (suspicions of live peers 1,160 to 1,235 against allowances of
  8,915 to 9,072 over 40 seeds; every detection test the same). The rule that stood beside the
  doubling, `β` at the margin in force doubled past the configured one, had a factor no rule gave;
  it is gone, and in the simulation's worlds that change the detectors keep their allowance
  without it (§3, item 11). **The allowance** is the sum, over every heartbeat taken that ended a
  gap a freshness point judged, of the bound that point put on the heartbeat's coming past it: `β`
  at the margin in force on the arrivals as they stood when it came (the link's latenesses; the
  behaviour a margin of the node's evidence was imposed from, while that margin judged; for a
  peer's first heartbeat, the bound its judgment from the attach put on it), not as the
  configuration assumed. Each heartbeat taken is the one mistake its predecessor's freshness point
  can make, so the allowance is the expected number of suspicions of a peer alive throughout,
  wherever the bound holds.
- **The echo** (RFC 5905 §8's on-wire round trip; RFC 3550 §6.4.1's LSR and DLSR). Each heartbeat
  echoes the latest heartbeat its sender had from the receiver: that one's send time and lateness on
  the receiver's clock, and the hold since its arrival. The receiver gets the network round trip on
  its own clock, `A − s_echo − hold` (a path for the election law's ballot, `round_trip`), and the
  sum of the two directions' delays from their schedules, `round trip + late_echo + late`, which
  bounds this heartbeat's delay since both are positive. The hold runs from the echoed heartbeat's
  arrival stamp. A kernel stamp is when it reached the host, so the hold covers any time it sat in
  the socket, a stopped receiver's included, and the round trip is the path's. A stamp taken at
  the read is when it left the socket: the hold misses the time it sat there, and the round trip
  counts it as the path's. The E2E harnesses' members stamped at the read on every platform, and
  a member stopped and let go left its peers' `T_E`, which their round trips to it enter, at up to
  1.5 s on macOS and 2.1 s on Linux (§2.9); they read the kernel's stamps on Linux and macOS since, as
  hyper-tokio's plane socket does, through its `Stamped` (a standard socket's receive with the
  stamps, for an owner that runs no tokio). On Windows the read is all there is (§3, item 5).
- **Judged before its own evidence: what the node measured of its links** (§3, item 10). A link
  whose own estimator has not configured is judged by the margin its node's evidence configures for
  it. That evidence is of two kinds, and the link takes the wider of them, each measure the larger
  (`Liveness::renew_evidence`, kept where either kind moves and read only for a link with no
  configuration of its own: computed at every heartbeat, it cost every configured pair three maxima
  it threw away, `docs/benchmarks.md`, "The node's evidence, kept"):
  - *the node's pool*, one more `LinkEstimator`, fed the lateness of every heartbeat taken on a
    link without a configuration of its own, and on every link until the pool has its evidence
    (hyper-swim's rule, §2.7; a pool fed by the young links alone, whose links all configured
    before it could measure, never measured, and a peer never heard from was never judged: found by
    `a_peer_never_heard_from_is_suspected`), one an arrival (`LinkEstimator::on_lateness`). The
    latenesses carry no clock offset, so links whose clocks differ pool. What it measured stands
    when a later stretch makes its `τ_int` unmeasured again (`pool_measured`), as hyper-swim's
    verdict and `configure`'s margin stand;
  - *the widest configured link*: the arrivals each of the node's links configured its own
    detector from (`Configuration::link`), each measure the largest over the pairs that have one,
    kept at each configuration made and each pair let go.

  The young link's margin is `qos::arrival_detector_at` at its interval and costs, from those
  arrivals with the deviation scaled by `√(1 + 1/n_L)` for its window `n_L` (a lateness's variance
  at a window of `n` is `V(D)(1 + 1/n)` for independent delays and the measured latenesses' is at
  least `V(D)`, so the scaled variance bounds `L`'s from above, the side Cantelli's inequality may
  err on), widened by what the link's own latenesses show so far (their mean and deviation, at its
  own window already); put in force as a configuration of the link's own is: the best at its
  interval while its unavailability is below one, the best over every interval the floors allow
  where it is one or more (which promises nothing), that interval asked of the peer, none where
  that is one or more too. Imposed at the link's interval alone, 8 of the simulation's 6,786 such
  margins had a `U` past one, at most 1.6; in a pair's unit test, elections of a second and one
  lateness in fifty unseen at a 10 ms interval, the margin so imposed was 1.28 s and still promised
  nothing, where the best's is 121 ms at its longer interval
  (`a_margin_of_the_nodes_evidence_that_promises_nothing_at_the_links_interval_is_not_its_margin`).
  It is imposed on the link's estimator (`LinkEstimator::impose`), renewed on the doubling
  schedule, at a poll as soon as the node has evidence, and charged to the allowance at `β` from
  the arrivals it was imposed from.

  *Why the widest, and why it keeps the bound.* `β = u + (1 − u)·V/(V + (α − μ)²)` grows with the
  unseen share `u`, the variance `V` and the mean `μ` at every margin (its derivatives in them are
  `1 − V/(V + x²)`, `(1 − u)x²/(V + x²)²` and `(1 − u)·2Vx/(V + x²)²`, `x = α − μ`, none negative),
  so a margin configured from any componentwise upper bound on the young link's `(u, μ, V)`
  promises a mistake bound no lower than the truth's: the bound holds wherever the evidence bounds
  the link. What makes a node's evidence a bound on a link it has not measured is the pool's
  premise, measured in §2.6: the stalls are the hosts', the receiver's and the senders' alike, not
  the paths'. The widest configured link needs no premise beyond the pool's, and dominates the pool
  over the same links: the pool's latenesses are a mixture of its links', so their chance of
  passing a margin is a weighted mean of the links' chances, each at most its link's bound and so
  at most the widest's. It is the better-founded measurement besides: a configured link measured
  itself at one interval, its `τ_int` within Madras and Sokal's window and its unseen share counted
  (§2.6, item 3), the conditions its estimator refuses to configure without; the pool's levels mix
  links and intervals. The young link's own latenesses widen it again, so it is never judged
  narrower than it has shown itself to be: in the simulation's former stalling world they were
  wider than the node's evidence often enough to move the survivors' 90th-percentile detection
  from 997 ms to 1,141 ms.

  *What the pool alone missed* (the Windows E2E, every platform). With three members, a survivor
  whose leader died in its links' first heartbeats has one live link, the only feed of its pool.
  That link configures once it has its own evidence, and its configuration asks the peer to send at
  its best interval, 0.25–7.4 s on Windows' 15.625 ms timer; from then the pool's errors came at
  that rate, and the dead leader's pair, unconfigured, was trusted (`Trust::Unconfigured`), its
  survivor refusing the other's pre-vote, until the pool had its own evidence: 43–118 s to elect on
  macOS, up to 29 minutes on Windows. Now the dead pair is judged at the first poll once its
  freshness point has passed and the node holds any link's own evidence. Held in the simulation
  (`a_peer_dead_before_its_links_have_evidence_is_suspected_once_a_sibling_has_its_own`: three
  nodes, the victim killed after a seeded share of the heartbeats it sent before any pair
  configured, seeds 0–31 of four worlds, Windows' timer and flush among them, every survivor
  noticing the death no later than its first poll past both its freshness point and its live
  link's configuration), in the real processes (`tests/processes.rs`) and in hyper-durable's shell
  (`a_leader_killed_before_its_links_have_evidence_is_replaced`). The time from the kill to every
  survivor's suspicion, median, 90th percentile and most over the 64 survivors of each world, in the
  worlds the simulation then had, whose parameters were picked:

  | world | the pool alone | the node's evidence |
  |---|---|---|
  | LAN | 33 / 349 / 576 ms | 23 / 39 / 86 ms |
  | hosts frozen up to 50 ms | 6 / 63 / 831 ms | 5 / 32 / 207 ms |
  | flushes stalled up to 60 ms | 89 / 1,199 / 13,829 ms | 107 / 1,141 / 3,919 ms |
  | Windows' timer and flush | 578 / 4,468 / 33,828 ms | 578 / 2,080 / 5,867 ms |

  In the worlds the traces measured (`docs/benchmarks.md`, "The simulation's worlds"), the node's
  evidence: macOS 198 / 606 / 1,404 ms, macOS with its log busy 436 / 1,312 / 3,302 ms, Linux in
  its VM 37 / 304 / 1,363 ms, Windows' timer and flush 677 / 1,990 / 2,301 ms; over a hundred times
  the seeds the most reaches 13–35 s, each the time a survivor took to hold evidence of its own (its
  live link's configuration or its pool's measure), every freshness point long passed.

  What remains is the live link's own evidence, which no rule can lend it: in the slow worlds it is
  the link's correlation, which a longer Allan level at the link's interval resolves ("The interval
  the evidence needs").

  A peer from which no heartbeat has come is judged from the latest moment its owner said it can
  reach the peer (`Liveness::reachable`: a connection made, its path keyed), or, before any, from
  the node's first poll with the pair attached: one interval at the node's own floor (the pool's
  premise is that the stalls, and the floors, are the hosts') and the evidence's margin for a window
  of one; its suspicion states that time as its bound, and a suspicion told holds until a heartbeat
  answers it. The time before is no silence of the peer's: a peer not yet started, or a path not yet
  up, carries no heartbeat of either side. And a stream backed off while nothing came sends at the
  first flush that proves a heartbeat once the peer is reachable, not at its backed-off slot, its
  back-off running on (each heartbeat states its gap, the rule the peer reads off it) until the
  peer's first heartbeat answers it. Judged from the attach, mantle's founders, started tens of
  seconds apart on one CPU, each measuring its devices first, suspected each other: a survivor given
  evidence by the third node 0.4 s after all three connected judged the other survivor, never heard,
  from its own start and suspected it at once, and their streams, backed off to seconds, first heard
  each other 1.3 s later; the survivor took the suspicion of its range's next leader into the term
  (the roll test, 2026-10-28). The simulation
  (`nodes_that_reach_each_other_late_judge_no_silence_from_before`) shows each half: judged from the
  attach, a node given evidence while its peer's host was starved stated a point a minute before it
  could reach the peer; sent at the backed-off slot, a node that flushed 10 ms after it could reach
  its peer sent it nothing for 0.58 s, until it heard the peer. `PairReport::judged` says a margin
  judges, `PairReport::freshness` the `η + α` in force, and `PairReport::interval` the interval the
  peer's heartbeats come at, or a longer one asked, judged or not: what an owner waiting on a young
  link's evidence waits past.
- **Judged with no evidence of its own: a starved pool, and the node's own stream** (§3, item 10).
  The node's evidence comes from its links' heartbeats; a node all of whose links fell silent
  before its pool measured anything and before any link configured is fed nothing more, and judged
  no pair it had heard: as a leader it led for ever and committed nothing, and its followers, which
  heard it, trusted it for ever (mantle's node simulation, the leader's plane deafened at its
  election: 36 heartbeats taken, none judged, nothing moved for 3.1 s and for good). Two things it
  holds still say something:
  - *its pool's latenesses at their most correlation* (`LinkEstimator::arrivals_most_correlated`).
    The unseen share is `1/(m + 1)` over `m = n/τ_int` independent arrivals, and `τ_int` is at most
    `n`: the mean of `n` latenesses of variance `V` has variance `(V/n)(1 + 2·Σ_k (1 − k/n)·ρ_k)`,
    at most `V` whatever the correlations, and `τ_int` is that over `V/n`. So at least one
    independent arrival, and an unseen share of at most a half, which no measured `τ_int` exceeds;
    the mean and deviation are the latenesses' own;
  - *its own stream*: one more estimator, fed the lateness of each heartbeat the node sends past the
    slot after the one before it, which is what its peer takes it as but for the path (a skipped
    slot's wait and the flush's included). It is fed while the node is deaf as while it hears, and
    measures its own `τ_int` as any link does. Under the pool's premise, that the stalls are the
    hosts' (§2.6), it stands for the peers' streams as the node's floor stands for their intervals
    (a peer never heard from, above). It is fed only while the node has no measured evidence.

  Once the pool *starves*, the node's pairs that wait for a margin are judged by the wider of the
  two, through the same margin as the node's evidence (`Pair::pool_margin`): its interval asked of
  the peer where the margin at the link's own promises nothing, as it must with an unseen share of a
  half. The pool starves once it has gone without a heartbeat for as long as the slowest link heard,
  at the interval it stated, would take alone to bring it to the count at which `τ_int` can first be
  measured (`LinkEstimator::first_measure`, 56: seven windows of the first level of at least
  `c = 6`) and at least to twice what it holds (the doubling an estimate is renewed on,
  `docs/research/timing.md`): never less than 28 of that link's intervals. At the summed rate of the
  links heard, a pool fed by one slow live link beside a dead peer's starved between the live link's
  heartbeats (17 polls of `a_peer_dead_before_its_links_have_evidence_...`). A node any of whose
  links goes on feeding its pool never starves, and waits for the pool's measure as before. Over 256
  seeds of every test of the simulation the fallback judged at a poll in two: in 8 of the 1,024 runs
  of `a_peer_dead_before_...`, where the survivor's one live peer went silent for as long (Linux seed
  80: its heartbeats 25 and then 58 ms apart on a 2 ms link, the other peer dead), with the time to
  notice the death no worse (median / 90th percentile / most against `1b85eaf`: macOS 97 / 500 /
  1,097 ms against 94 / 519 / 6,747, busy 105 / 931 / 2,146 against 105 / 947 / 2,146, Linux 54 /
  210 / 529 against 55 / 214 / 646, Windows 542 / 2,147 / 4,066 against 537 / 2,156 / 4,066); and
  in `links_young_...`, whose devices slow for good to 741 ms flushes and whose pools do starve, the
  links still configured (macOS 220–513 s after the slowdown at the default eight seeds against
  257–618, Linux 276–449 against 280–493; the victim suspected 8–23 s after its kill against 10–19,
  and 4–8 against 4–8). The starved node is polled at its own heartbeats, so it asks no wake for
  the starvation: a wake of its own moved every run's timer draws (one more sample of `G` each), and
  with it every healthy run's numbers, where the fallback judged nothing. A margin a pair took so is
  renewed at its next heartbeat once the node's evidence is
  measured (`pool_margin_due`); a poll imposes a first margin only, as before, since one re-imposed
  at a poll moved a point the pair was held to after it passed, untold (`links_young_...`, 256
  seeds). A node that never heard a peer has no link to starve and is not covered (`docs/STATUS.md`).

  `a_node_deaf_before_it_has_evidence_suspects_every_peer`: three nodes, one deafened (every
  heartbeat sent it lost, frozen or not) after a share of the heartbeats it takes before any pair is
  judged in the same seed's run, drawn from the seed; it must suspect both peers within the bound
  each suspicion states. On `1b85eaf` it never did, and its run took the simulation's trace bound
  (157,532 words). Now, over 256 seeds of each world (510, 508, 512 and 512 suspicions; some draws
  fell past the evidence), from the deafening, median / 90th percentile / most: macOS 295 / 510 /
  1,789 ms, macOS with its log busy 759 / 1,235 / 3,315 ms, Linux in its VM 108 / 231 / 2,816 ms,
  Windows' timer and flush 1,207 / 1,750 / 3,076 ms. Fed only the pool's latenesses, a node deafened
  in its first two never judged: no deviation, and only its own stream had one.
- **A restart** (§3, item 10). Runs are ordered: a node's run (`Settings::run`) is a count it keeps
  durably and raises at every start, before its stream's first heartbeat. A heartbeat of a later
  run than the latest taken from the peer is reported as `Change::Restarted { peer, at_ns }` before
  the trust the heartbeat leaves, for the owner to call the core's `restarted` (trusted, and leading
  nothing it led), and counted once in the MTBF's evidence; one of an earlier run is refused
  (`Refusal::Stale`). The plane keeps two epochs a peer (`hyper-datagram`, `epochs_per_peer`), so a
  heartbeat the old run sent can open after the new run's first: with a run that had no order (a
  boot nonce from the OS's random source, a process id) it was taken as a restart back to the old
  run, and the new run's next as another, two spurious restarts and two failures, each making the
  followers of the restarted node's groups drop their leader and campaign (the wire is version 2
  since; `a_superseded_runs_heartbeat_is_stale_and_its_restart_counts_once` counts three restarts
  and three failures under the old rule, one and one now). A run number reused across starts (a
  process id the operating system gave again) made the new run's heartbeats, numbered from zero,
  stale for good. How an owner keeps it: as a record of its node written whole before the run is
  used (to a temporary name, the platform's full flush, a rename, its directory's flush, its
  CRC-32C checked on read: `hyper_block::record`), as the E2E harnesses' members keep theirs beside
  their logs (`hyper_raft_e2e::run`) and hyper-liveness's real-process members beside their files; a start that
  crashed before its run was durable sent nothing under it, so the next may take the same number.
  The run is the node's, not a group's, so it is not the shell's to keep: hyper-durable's `Kind::Start`
  is a compaction's new start of a group's log, written when the log is compacted, not when the
  node starts, and a node's replicas come and go. mantle keeps it with its node's other records
  (`crates/node/src/layout.rs`, written whole the same way); its random `Incarnation` has no order
  and cannot be the run. The owner is then told a suspicion only if the heartbeat leaves the peer
  suspected. Changes are reported only where what the owner
  was told differs: the owner trusts a peer until told otherwise, so trust after a suspicion is told
  and trust after nothing is not. Both ways, at every heartbeat and every poll:
  - a peer no margin judges is one the owner trusts, so a heartbeat that leaves a peer told
    suspected judged by no margin (its first, from a peer suspected from the attach, when the
    node's evidence went with a detach or gives no margin at its interval) tells it trusted;
  - a margin imposed at a poll (the node's evidence's) that finds a young link's latest heartbeat
    already past the next freshness point leaves the peer suspected with no freshness point passing
    then, and the poll tells it, from that point (`LinkEstimator::freshness`). Untold, the detector
    held the peer suspected while its owner trusted it, and a peer that died in its links' first
    heartbeats was never reported (a pair's unit test; the simulation's worlds had not reached it).
  The simulation holds every node's owner to it after every step (`told_is_believed`).
- **A stop announced** (2026-10-24, asked by mantle). The MTBF counts what a detector must catch
  (§2.2: a crash, detected within `E(D) + α + η`, then an election), and a node its owner stops in
  order hands over what it leads before it goes (mantle's orderly stop: each range it leads
  transferred and shown led elsewhere), so its stop and its next start are no failure; counted one,
  as every restart was, a rolling update charged each node's peers a failure at every roll, and a
  node started with no history (`Exposure::new()`) read an MTBF of twice a few seconds from it. The
  owner's announcement (`Liveness::stop`) sends each peer the run's last heartbeat, flagged
  `stopping` (the flags' bit 1, `codec`), which claims no life, so no flush proves it and the
  receiver takes from it only that the run it took last has ended in order. The receiver then counts
  that run's successor's start, or its own letting go of the pair while it suspects the peer, as no
  failure (`Taken::after_stop`), answers the announcement once with its next heartbeat, which echoes
  it and is proven as any (since 2026-10-25), sends the ended run nothing else, where each heartbeat
  to it asked a flush of its own, and answers its successor's first heartbeat at once, numbered
  next, skipping no slot of the stop (`Stream::resume`). It suspects the peer at once and until the
  successor's first heartbeat (`Change::Stopped`, since 2026-10-25): the announcement is the peer's
  own word that its run has ended, which the run's freshness point would say only the detector's
  margin later, and a heartbeat of the stopped run the announcement overtook is refused as stale
  (§2.9, "A voter's stop announced"). The stopping node learns that a peer took it from the echo of
  the answer (`Liveness::stop_taken`), and until then sends the announcement again at the stream's
  interval, so that a lost announcement, or a lost answer, is asked again as a heartbeat would be;
  stamped after every heartbeat the stream sent before it, an echo of it names an announcement
  alone. A node that announced may run on, its members leading and following, as an owner that
  announces before it hands over does: its polls judge as before, and send the announcement and
  nothing else. Taken by a build that reads only the echo's bit (which refuses it as malformed, the
  version unchanged so every other heartbeat of a new build reads as before), it costs what an
  unannounced stop costs, and is never answered. An owner keeps the evidence across its runs with
  `Liveness::history` and `hyper_timing::Exposure::of`. Tests:
  `a_restart_after_an_announced_stop_is_no_failure_and_the_stopped_run_is_sent_nothing` (the third
  node of three announces its stop and stops, in the four worlds, 8 seeds each: its peers count no
  failure at its restart, sent it only the answer after the announcement, and answered its new run
  at once, numbered next; a peer let go while suspected after it counts none). With the rule taken
  out, a failure was counted at the first seed; with the gate on sending taken out, 92 heartbeats
  went to the stopped run in 10 s.
  `a_stop_announced_is_answered_once_and_the_stopping_node_knows_it_was_taken` (the third announces
  and runs on, its first announcement to the first node lost: it knows both took it, the first only
  after an announcement sent again; each peer answered each announcement it took once and sent
  nothing else; the third sent nothing once answered). `--bench allocs`: 0 allocations,
  reallocations, bytes and faults a heartbeat in every cell, 89 to 130 ns a heartbeat.
- **The detection bound** each suspicion states: NFD-E suspects at `τ_{h+1} = EA_{h+1} + α` on the
  receiver's clock, and the sender's last heartbeat was due at `σ_h` on its own; the time between
  is `τ_{h+1} − σ_h − θ`, `θ` the clocks' offset. Each echoed heartbeat `j` bounds `θ` from below:
  its delay `A_j − σ_j − θ` is at most the sum of the two directions' delays the echo gives,
  `S_j`, so `θ ≥ A_j − σ_j − S_j` when it came, and the clocks drift apart by at most RFC 5905's
  `PHI` each since. So `(τ_{h+1} − σ_h) − (A_j − σ_j − S_j) + PHI/(1 − PHI)·((τ_{h+1} − A_j) +
  (σ_h − σ_j))` bounds the time from the sender's last schedule, and so from its crash, to the
  suspicion, for every echoed `j` of the run; the tightest is kept, its order among the `j`s the
  same at every suspicion (`bound`). No clock synchronization or path symmetry enters it, and
  heartbeats that carried no echo (a peer's first, before it heard from this node) leave it
  stated. Its form before, `η + α` and the mean of the echoed sums over the expected arrival's
  window, was unstated while any heartbeat in the window carried no echo: a survivor's suspicion of
  a stalled member at one CPU stated none, once in twenty runs (`docs/benchmarks.md`, "Quiet only
  while every member is heard"; `a_suspicion_states_its_bound_once_any_heartbeat_was_echoed` fails
  on it). And it kept a ring of the window's sums a pair, the estimator's own size, which the
  running best replaces.

**The API** the core's suspicion-started elections (L-2) and the shell consume (`src/lib.rs`):
`Liveness::new(Settings { local, run, max_peers, history, resolution })`, `run` the node's durable
count of its starts, `resolution` its clock's (§2.4); `attach`/`detach` a group's peer; `on_durable(write, started, durable)`; `on_heartbeat(from, message,
arrival_ns, out)`; `on_wait(deadline, woke)`, a wait for `wake()` the owner began before it and that
ended at or past it, whatever ended it (§2.4: what `G` is made of); `poll(now, out)` and `wake()`, with `Output::{heartbeat, flush, change}`;
`Change::Suspected(Suspicion { peer, at_ns, noticed_ns, last: { seq, arrival_ns, due_ns, sent_ns },
detection, detector })`, `Change::Trusted { peer, at_ns }` and `Change::Restarted { peer, at_ns }`;
`trust(peer)`, `suspected()`,
`configuration(peer)` (the election law's base is `current.interval + current.margin`),
`round_trip(peer)`, `report(peer)` (`sent`, `taken`, `unproven`, `suspicions`, `allowance`,
`configurations`, `configured`, `judged`, `freshness`, `interval`), `set_election(peer, T_E)`,
`flush_mean()`, `granularity()`, `floor()`, `mtbf()`.
Every refusal is typed. The owner's contract: feed every message stamped before a time before
polling at it, reading the clock for that time before the socket, which then holds every datagram
stamped before it (hyper-tokio's `PlaneSocket::receive_ready`; read after the socket, a stop
between the two left the stop's datagrams unread, and the poll suspected a peer whose heartbeat had
come: traced in the process test once its mistakes were checked exactly); the core takes `suspect(node)`,
`trust(node)` and `restarted(node)` from the changes (hyper-durable's `Owner::believe`).

**Bounds.** Pairs at most `Settings::max_peers` (placement's), typed refusal past it; groups per pair
a `u32`; one liveness write out at a time; per pair one boxed estimator (its ring the drift bound's
size, §2.6, resized in place for a longer interval) and the echoes' best bound on the clocks'
offset; per node
one pool, an estimator at the first fed link's interval, boxed. Once each pair is configured, a
heartbeat sent and one taken allocate nothing.

**Tests.** `tests/sim.rs`, one clock, and a world as a host's traces measured it
(`tests/support/worlds.rs`; `docs/benchmarks.md`, "The simulation's worlds"): one-way delays,
flushes and an owner's timer lateness drawn by the inverse transform from measured quantiles, and
the host's measured freezes replayed from a point of the trace each node draws; the owners compute
`T_E` from the library's law. The worlds had been picked (uniform delays, a stall chance and
length, a loss rate, hosts frozen up to 50 ms about every 250 ms); macOS's trace has 103 freezes in
300 s, 67 of them in one 31 s burst, the longest 575 ms and 1.21 s, and no loss. An owner's timer is
set to the stream's wake after every call and fires late by a lateness drawn once, when its
deadline is set, as hyper-sim's world fires a timer (`World::wake`); the harness had drawn the
lateness again at every turn of its loop and anchored it at the present, so while other nodes'
events kept coming a due wake was pushed past the world's bound (a death noticed 84 µs past its
freshness point where wakes are at most 80 µs late), and the soak at ten times the seeds failed two
tests under that model and passes all under this one. A frozen node's owner does nothing, and at
the thaw takes what arrived, each datagram judged at its kernel stamp, and what completed, then
polls once, as `LinkEstimator::on_heartbeat` asks of its caller: a poll after each held datagram
found the freshness point of one whose successor it had not yet taken, a false suspicion a
datagram (59 of live peers against an allowance of 10, one seed). The draws are hyper-sim's
SplitMix64, a stream a source (a node's timer, disk, groups' writes and host, a directed link), so
a change in one node's timing moves no other source's draws. Each test's seeds are a space of its
own, `HYPER_LIVENESS_SEEDS` of them for a soak (from the `HYPER_LIVENESS_SEED`-th); each runs until
the facts it asserts on hold (every pair configured, every live pair through a renewal of its
configuration, every survivor holding the victim suspected), never to a picked horizon; and every
node's owner is held to the contract after every step. No test decides by a confidence level. Each
node keeps a record (`tests/support/record.rs`, the process test's members too): every heartbeat it
fed its stream, with its run, number, kernel stamp, schedule and send, what the stream made of it
and the trust it held of the peer after; every poll that told a change, moved a trust or came at or
past a point a peer was held trusted to; every change told; every heartbeat sent. Every suspicion
in the records is traced to NFD-E's rule exactly: its heartbeat is the latest the node took from
the peer before the call that told it (or the one that call took, where it came at or past its own
successor's point, a configuration the take made having restated it); its freshness point is the one
the stream held the peer trusted to before that call (where it held none, the point the margin
given in that call set); the call came at or past the point and noticed it then; and no heartbeat of
the peer's taken after was stamped before the point. Every heartbeat and every poll at or past the
point a peer was held trusted to told its suspicion there, so none is missed. Every count a node's
report states of a peer (the suspicions, the heartbeats taken, refused for their proof and sent, the
slots skipped) is its record's, after every step of the simulation and at every state line of the
process test. What became of the heartbeat each point awaited is reported: taken late and how late,
its slot skipped by its sender, refused, lost, a new run's, none sent. The suspicions of live peers
against their allowance are the model's figures, reported (`docs/benchmarks.md`), never asserted,
since no run's count tests a bound on an expectation. A stream made to suspect 20 ms early, to
judge at half its polls, to drop one heartbeat in five it says it took, or to leave a suspicion
uncounted fails the trace or the count at once. Live peers configure and are
trusted (8 seeds); no heartbeat leaves without a newer flush made after the previous was due (with
and without the groups' own writes); a killed peer is suspected by every survivor within the bound
each states from the peer's last schedule (16 seeds); a stalled disk is suspected so too, and the
stalled node still hears its live peers (8 seeds; the disk stalls while every peer trusts the node,
since a peer that suspected it in a freeze just before held that suspicion through the stall, seed
86 of 800); a sender behind its schedule for every other slot, at a receiver whose timer is late
past the interval, has a margin past the skipped slot configured, an unavailability below one, and
no suspicion once configured (`a_sender_that_skips_slots_is_late_not_lost`: under the product
bound it was fed half its slots as losses and configured `α = 0`, `U` 10); an owner whose every
wait for a wake a message ends 300 µs past it, before its 1 ms timer, has `G` 300 µs from the first
and takes every heartbeat, where counted only as the timer ended them none counts and every
heartbeat is refused (`a_wait_a_message_ends_past_its_wake_measures_the_wake`); a thousand groups
send what one does and an unshared pair is silent; a restarted peer is reported restarted once by each other node, trusted again by
the detector in force and counted, its old run's last heartbeat refused as stale; every refusal.
Problem 1 and item 10, over seeds 0 to 31 in each of three worlds, macOS, macOS with its groups
keeping its log busy (its flushes back to back) and Linux in its VM
(`every_link_configures_or_suspects_a_crash_within_its_bound`): every pair configures, none taking
more heartbeats unconfigured than any window holds (`WINDOW_LIMIT`, the drift bound's ceiling: a link
whose estimator has not measured its correlation in as many heartbeats as any window could average
is one no window resolves), at most 486 heartbeats; then one node is killed after a share of the
heartbeats it sent before every pair configured in the same seed's run, drawn between none and twice
as many, and every survivor suspects it, each suspicion within the bound it states, by its own
configuration's margin (156), the node's evidence's (129), or, for a node never heard from, from the
attach (3). Before the fix, the former stalling world kept a link unconfigured for 5,775 heartbeats (its
floor followed down with each decaying mean, the estimator started again at each move), and a world
that is too correlated at its floor is refused by the estimator however long it runs
(`link::tests`). A peer never heard from is suspected by every other within the bound from the
attach (16 seeds). A peer dead in its links' first heartbeats, in a group of three, is suspected by
both survivors once they hold evidence of their own (above, "Judged before its own evidence"; 32
seeds of four worlds). At ten and at a hundred times every test's seeds, each passes: links
configured within 1,113 heartbeats, freezes of up to 1.21 s replayed (`docs/benchmarks.md`).
Property tests: the codec reads back what it writes and refuses every truncation, extension, kind
and version; the bound is its window's mean. `tests/processes.rs`, real processes over UDP on the
sealed plane through hyper-tokio's kernel-stamped socket, each liveness write a real write and
platform flush of a real file: one member's disk is stalled (its device thread stops completing
flushes) and every other suspects it within its stated bound from the last schedule, on the host's
monotonic clock, which the processes share; then one is SIGKILLed and every survivor suspects it so;
each member traces every suspicion it makes to the detector's rule as it happens, from its kernel
stamps (the first heartbeat it takes from the peer after the one the suspicion judged from was
stamped no earlier than the freshness point), and one that does not trace fails the test; the live
members' suspicions against their allowance are reported. A second group of three kills a member as soon as it has heard
every peer and sent to each, and each survivor suspects it no later than its first poll past its
freshness point (plus the latest lateness of its wakes) and the state line in which it stated its
live link configured. The test derives nothing; it waits on facts, each for as long as the members
move toward it: a quiet period derived from their states (their pairs' `η + α` or intervals, their
longest flush, their wakes' lateness, their reporting period) that passes with nothing moving fails
the wait with every member's last state. Without that end, a stall the stalled member's device
thread never took (its queue held a flush and refused the stall) left its peers trusting it and the
supervisor waiting: 1 h 45 min on CI's ubuntu-24.04-arm before it was cancelled. The test looped on
that runner reproduced it in its 31st round, the dump naming the refused stall; the queue now has
room for every request ever outstanding, and each member binds its own port (a port picked and
released for it was taken by the other test's member as both started).

### 2.9 Elections by suspicion in the core (L-2, as built)

`crates/hyper-raft/src/watch.rs` and `src/raft.rs` (`Config::elections`). A member that elects by
suspicion (`Elections::Suspicion`) takes no ticks: `RawNode::tick` is refused. `Elections::Ticks`
stays, raft-rs's rule, for the raft-rs differential (which compares against raft-rs's tick timer)
and the owners that still tick.

**What the owner gives the core.**
- `RawNode::suspect(member)` and `RawNode::trust(member)`: what its detector of `member`'s node now
  believes. Per member of a group; the owner fans each node's event out to the groups with a member
  on that node, which is per group only when a node's standing changes. A member is trusted until
  its owner says otherwise, so a member opened with no word from any detector trusts everyone.
- `RawNode::restarted(member)`: the node came back as a new incarnation. It is trusted, and leads
  nothing it led before. A leader probes it from what it is known to hold, its window emptied: what
  was in flight went with the incarnation that stopped (core step R-7; with a window of one byte, a
  leader waiting on ten such messages freed one a beat, `HeartbeatAnswers::Bare`, and the group
  looked stalled for longer than the schedules' quiet period, seed 478 of the faults at rest).
- `RawNode::set_timing(Timing { span, round, election })`: `Timing::of(&ballot, &span)` from the
  law of §2.3, `span` the `W` the ballot chose, `round` the ballot's `broadcast_tail` (the slowest
  voter path's tail over `G`, plus the mean flush) and `election` the `T_E` the law expects at that
  span, against which a learner's catch-up round is judged (`RawNode::catch_up`, `docs/raft.md`
  §3.2, R13). Given again whenever the ballot moves.
- `RawNode::wake(now)`, the owner's monotonic clock in nanoseconds, after each call it makes and at
  `RawNode::deadline()`; the core reads no clock, and what a call arms is timed at the next wake.
  A group with nothing timed has no deadline and is woken for nothing.
- `RawNode::hold_campaigns(held)`: the owner holds the member's campaigns (a write that waits for
  room; a log that may lack what it acknowledged the core judges itself, `docs/durable.md` §5.2).
  Everything else goes on.

`Config::validate` refuses elections by suspicion without pre-vote and check-quorum: a member that
opens knowing no leader campaigns, and without pre-vote one that restarted in an idle group would
spend a term and depose a leader that never left.

**The rules**, each with its source and, where the schedules found it, the run that did:
- **A follower campaigns when it trusts no leader**, after the law's draw, `election_delay(W, seed,
  index)` uniform on `[0, W)` (`ElectionTiming::delay` is the same draw). It trusts a leader while
  it knows one, its detector does not suspect it, and the configuration it counts by, the newest its
  log states, names it a voter (a leader that is none leads only until that configuration is
  committed, and hands over once it applies it; `docs/raft.md` §3.4). A suspicion withdrawn before the delay ends cancels the campaign.
- **Every arming draws anew** (`Watch::draws`, the next draw's index): a member's delays are
  independent across elections, as Raft's randomized timeout is drawn anew at every reset (§5.2,
  §9.3) and as the law's split probability takes them. A draw kept until it fired, as the campaign
  count once indexed it, is not: a member whose delay never fired keeps a long one while those
  whose delays fired draw again, so the delays an election runs on lean long. The split test below
  found it, 135 first rounds of 1,000 splitting against the law's 110.8 with the draw kept, and 99
  with a draw at every arming (`every_arming_draws_anew` fails on the kept draw). Where detectors
  are often wrong the long delays had a use the law does not count: they outlasted short wrong
  suspicions, so fewer campaigns ran on them, and a campaigning member knows no leader to forward a
  proposal to. The schedules, wrong one time in ten, commit 5.5 % fewer fast-track entries by
  suspicion with the draw anew (`crates/hyper-raft/ORIGIN.md`, "A draw at every arming"); the cost
  of a campaign on a wrong suspicion is not in the law's expected time, which takes the suspicion
  as right (§3 item 12).
- **When the delay is counted from.** From now where the event is common to the followers: the
  detectors suspected the leader, or the members opened together. After any other reset — a new
  term, a campaign lost or refused, a vote granted, a leader that stopped leading — a round
  (`Timing::round`) and then the draw, as a reset gives a whole election timeout on ticks (Raft
  Figure 2: granting a vote resets the timer). A candidate whose campaign is unresolved draws again
  a round after it began. Without the round, five-voter fast-track schedules held a leader in 5 %
  of their steps against 17 % on ticks, their candidates rising within one another's rounds; with
  it, and a round tail that covers the schedules' vote round, 18 % (`tests/pipeline.rs`;
  `crates/hyper-raft/ORIGIN.md`, "L-2").
- **A member campaigns only while it and the members it trusts are a quorum** of each half of its
  configuration: a campaign that cannot win is not run, and costs nothing while a partition lasts.
- **A pre-candidate its detectors leave no quorum stops asking** and follows the leader it left
  again, in its term (`Raft::stop_asking`, `Watch::left`): its campaign could win only by the vote
  of a member it suspects, and the leader it left, which leads on, grants no vote but a forced one.
  While it asked it dropped what that leader sent (a pre-candidate does not hear a leader it
  suspects, below), so the leader, with no other voter up, committed nothing.
- **A leader its detectors leave no quorum leads on** (it and those it trusts are no quorum of
  either half: check-quorum from the detectors, dissertation §6.2) and hands over only to a voter
  that can be elected without it: its order to campaign (next) carries `IF_ELECTED_WITHOUT`, and the
  heir campaigns on it only where it and the voters it trusts, the leader apart, are a quorum of each
  half of its own configuration (`Raft::takes_order`). Until 2026-10-24 it stepped down at once, the
  detector having waited its `η + α`; "A leader its detectors leave no quorum", below, has why it no
  longer does and what that keeps.
- **A leader left no quorum, and a leader that stops leading in its term, hand over**: a transfer's
  order (`MsgTimeoutNow`, dissertation §3.10) to a voter, which campaigns at once, unconditionally
  from a member that leads nothing (its vote is free) and only where it can be elected without the
  leader from one that leads on. Its followers trust its node, which lives, and on ticks their
  lease would have run out; nothing else would make them campaign. The schedules found it twice: a
  leader that removed itself with no voter holding its whole log (seed 7 of the four settings), and
  one that stepped down for want of a quorum. The heir's campaign moves its voters to a later term,
  where they know no leader, and an heir that cannot win leaves them there all the same. Until its
  term moves, or it follows another leader of it, or (leading) its detectors leave it a quorum again,
  a member hands over again a round and a draw after the last, as a candidate asks again, for the
  order may be lost, but never within the election the law expects (`T_E`, `Timing::election`) of its
  last order, nor, having led, campaigns within it (`Watch::ordered`): each order may force a
  campaign, and a second before the first can finish makes two candidates that split the vote.
  Re-ordered a round and a draw after the last, about a millisecond on loopback, stepped-down members
  forced a new heir every 4 to 9 ms and two within one millisecond, and votes split (mantle's cluster
  suite pinned on Linux at `eb85154`, 776 orders in one round of it;
  `no_heir_is_ordered_within_an_expected_election_of_the_last`: orders 4.12 ms apart against a `T_E`
  of 4.40 ms without the rule). A member of a later term answers an old order (as it answers an old
  leader's heartbeat), which moves the sender's term.

  *Who the heir is* (`Raft::hand_over`). The heirs are every other voter, in order: those the
  leader's detectors trust before those they suspect, then the most of its log held first, then by
  id; each hand-over names the next (`Watch::handovers`, from the first again at each term the member
  leads and each time its detectors leave it no quorum), so the first order goes to the trusted voter
  that holds the most. A leader left no quorum orders at once only where it still trusts a voter:
  trusting none, it may be the one that stalled (a host that froze suspects every peer at once),
  while its followers trust it, so it orders a round and a draw later, and not at all if it trusts a
  quorum again first, which ends the stall with nothing lost: no term moves. Ordered at once, the
  heir's campaign moved the group's leadership at every short stall: mantle's cluster tests on a
  loaded Linux runner (run 39525134119, job 118977876472) cut a leader off, let the others elect,
  rejoined it, and found the leader elected during the cut replaced around the rejoin in three
  tests of three (`a_leader_that_suspects_every_voter_for_less_than_a_round_leads_on`, red on
  `757740c`; until 2026-10-24 it stepped down and was elected again in a later term). A voter the
  leader suspects is still an heir. A spare that replaces a failed voter
  is an heir the leader trusts while it has not taken the joint entry and refuses the order as a
  learner by its own configuration; the next order goes to the next heir
  (`a_leader_whose_heir_is_a_spare_that_has_not_taken_its_change_still_hands_over`: `{1, 2, 3}` to
  `{1, 2, 4}`, 3 dead, the leader suspecting 2 as well; orders `[4, 2]` and 2 elected, where on
  `1b85eaf` the orders were `[4, 4, 4, 4, 4]` and no term moved, the one trusted heir named for
  good). A suspicion is one-way evidence: that the leader does not hear a
  voter says nothing of whether the voter hears the leader, and a leader is left no quorum exactly
  when it and those it trusts are none, so it may suspect every other voter while they all hear it
  and trust it. Taking heirs only among the voters it trusted, it handed over to none, could not campaign
  itself (it trusts no quorum), and the range stayed leaderless for as long as its suspicions lasted:
  for ever under one-way loss (mantle's node simulation, a leader whose plane went deaf, seed 1: it
  suspected both followers at 9.2 ms and sent no order, and the cell elected again at 335 ms only
  because the deaf leader's own stream degraded until its followers suspected it by mistake), and
  on a starved host until its peers' heartbeats came back (mantle's Windows CI, run 39503516282: three
  `mantle node` processes on a 2-vCPU runner running seven process tests, no fault injected, term
  2's leader suspected both followers, stepped down with no heir, and both followers trusted it for
  the test's 4.63 s). The turn passes over every heir, not only those that hold the most: the first
  may be dead, or one that cannot campaign (a learner by its own configuration) or cannot win while
  its followers keep their lease on the leader (a leader that restarted marked named such a member
  again and again, core step R-7, seed 75 of the faults at rest by suspicion). A leader that leads on
  knows what each holds; a member that led and leads no more does not, its followers' progress
  reset (`Raft::reset`), as a restarted leader's is, so its orders turn through the heirs it trusts
  and then the rest. Tests (`tests/suspicion.rs`):
  `a_leader_that_suspects_every_other_voter_hands_over_all_the_same` (leader 1 of three suspects 2
  and 3, which trust it for good; it orders a round and a draw later; on `1b85eaf` no order and no
  leader for the quiet period) and `a_dead_heir_that_holds_the_most_does_not_absorb_every_hand_over`
  (leader 1 of five is left no quorum trusting only 2, which alone holds its last entry and is dead,
  then suspects 2 as well; on `1b85eaf` no leader within the quiet period), each red before; and
  `a_leader_that_led_before_hands_over_first_to_the_voter_it_trusts`, red with the turn counted
  from the member's start, which the second time it was left no quorum named a suspected voter
  (`[2]`, where it trusted only 3).
- **What ends a follower's trust in its leader**, besides its detector: a request for votes from
  that leader (a member asks only while it does not lead, and terms only rise at it); its
  incarnation's end (`restarted`); a configuration that names it no voter; and a request from a
  member already in a later term than the follower's (`message.term > term + 1`: with pre-vote a term
  moves only by a campaign a majority let through, and the leader of the follower's term is deposed
  once it and the asker speak). The schedules found each: a leader stepped down and its followers
  kept refusing its own campaign (seed 1); a removed leader's follower trusting it (seed 7); a new
  voter with an empty log trusting a leader of an older term and refusing the one candidate that
  could win (seed 2313 of 10,000).
- **A member that voted for itself in its term may have led it.** It opens treating the term as
  one it led — it campaigns, or hands over if held or not a voter — until its term moves or it
  follows another leader of the term (a term has one leader). Messages it sent before it stopped
  may still arrive and make a follower trust it again; its followers' detectors seeing its restart
  cannot undo a heartbeat delivered after (seed 1322).
- **Pre-vote keeps its role.** A member that trusts its leader neither grants a pre-vote nor moves
  its term for a vote request (dissertation §9.6: no pre-vote is granted while a leader is heard;
  here, while it is trusted). A leader asked for a vote by a member of its group answers with a
  heartbeat: that member knows no leader, as one that restarted while its group was idle does, and
  nothing else would tell it.
- **A leader beats only while its group has work in flight**: a transfer, a read, or a member it
  trusts that is behind it, has not said it holds the commit, is probed, sent a snapshot or has
  messages out. Its beat is a round of heartbeats once a round tail after the last (the
  retransmission timeout RFC 6298 §2 computes, mean plus four deviations over the granularity, as
  RFC 9002 §6.2.1's), which recovers what was lost. A group with nothing in flight is sent nothing
  and woken for nothing. A member the leader suspects is left out, as CockroachDB quiesces a range
  whose behind replicas are on non-live nodes, while the members it trusts leave it a quorum; left
  none, it counts them all, for it commits only by some it suspects, and an append lost on its way
  to one waited, unsent again, until the leader trusted it
  (`a_leader_without_a_trusted_quorum_beats_the_voters_it_suspects`, red on `313ada8`). A leader
  that trusts a member again sends it a heartbeat, as CockroachDB wakes such ranges when the node
  becomes live (`replica_raft_quiesce.go`, `Store.nodeIsLiveCallback`; `docs/research/timing.md`).
  What it sent the member while suspecting it, it takes for lost, as raft takes a transport's
  report that a member is unreachable (`MsgUnreachable`): the window is given up and the member
  probed from what it is known to hold. A member cut off while its group committed was sent a
  window of what the cut lost, and a full window is asked about only once a beat passes
  unanswered: without the rule it caught up a round tail after the heal, and never at a leader whose
  owner had given it no timing (hyper-raft `ORIGIN.md`, "Trusted again, what was sent while
  suspected is taken for lost"). One with nothing in flight that holds the leader's whole log lost
  nothing and is not probed, trusted again or seen to start again (`Raft::holds_all`): probed, it
  could answer only with nothing new, which moves no probe on (`Progress::maybe_update`), and the
  leader beat once a round, a heartbeat to every member, until the group's next write, after every
  mistake its detectors withdrew (`a_leader_that_trusts_again_a_member_that_holds_its_log_goes_quiet`,
  red on `313ada8` and `af01c51`: the idle group never came to rest).
- **A transfer** is given up `TRANSFER_ROUNDS` (two) rounds after it began, the order reaching the
  transferee and the new leader's append coming back with the transferee's vote round between
  (dissertation §3.10: given up when not finished within an election), or at once when the
  transferee is suspected.
- **A sole voter** campaigns at once, timed or not: it has no one to split a vote with. It
  campaigns once a term: its vote for itself counts once the write that holds it is durable
  (`docs/durable.md` I9), and until then it waits for that write with no campaign armed, for a
  campaign at a wake before it moved its term past the write it waited for, and an owner wakes a
  member after every call (`a_sole_voter_waits_for_its_own_vote_and_campaigns_once`).

**A leader its detectors leave no quorum** (2026-10-24, found by mantle's roll test). Check-quorum
is a means for clients: "a leader in Raft steps down if an election timeout elapses without a
successful round of heartbeats to a majority of its cluster", so that the clients a cut-off leader
holds retry their requests with another server (dissertation §6.2, "Routing requests to the
leader"). Raft's safety does not rest on it (§3.6.3): a leader commits only what a quorum of its term
holds, and a read is answered only once a majority acknowledged a heartbeat round of its term
(ReadIndex, §6.4). A step-down by suspicion is worth what it lets the group gain: another voter
leading where this one cannot. A voter elected by the stepped-down leader's own vote is never that
voter: its request reached the leader and the leader's grant reached it, so the two exchange messages
and it could have followed the leader as well, and the group pays an election and a gap with no
leader for a leader no better placed. Where every quorum without the leader holds a voter that cannot
vote, one of three stopped in a rolling restart, every voter that could be elected needs the leader's
vote, and a step-down only costs. The leader cannot tell that case from the one the step-down is for:
a suspicion is one-way evidence, and its detectors suspect a stopped voter and a live one it does not
hear alike (the deaf leader above). Each heir can tell for itself, by its own detectors, whether it
and the voters it trusts, the leader apart, are a quorum. So the leader leads on and orders its heirs
in turn as a stepped-down leader did, timed as before, and each order tells the heir to campaign only
where it could be elected without the leader (`proto::IF_ELECTED_WITHOUT`, `Raft::takes_order`). A
deaf leader's followers hear one another, and the heir told is elected by them
(`a_leader_that_suspects_every_other_voter_hands_over_all_the_same`); with the third voter stopped,
the heir suspects it, does nothing, and the group keeps its leader and its term. The follower's side
is the same argument: a member campaigns only while it and those it trusts are a quorum, and a
pre-candidate that loses that quorum stops asking and follows the leader it left again.

What it keeps. Election Safety ("at most one leader can be elected in a given term", Figure 3.2) and
the rest of Raft's properties are the votes' and the logs', which the rule leaves as they were: it
withholds a step-down and makes a forced campaign conditional, so it only refuses or delays a
campaign, which the TLA+ models already take at any time and with no reason (`docs/models/README.md`,
"What the model leaves out"); the model of the rule itself is below. The followers' lease, a vote
refused while they trust their leader (thesis §4.2.3, §9.6), is unchanged, and a leader grants no
vote but a forced one while it leads. No read is answered by a lease: the thesis's (§6.4.1) "assumes
a bound on clock drift across servers" and rests on a majority's acknowledgment of the leader's
heartbeats, so a leader that leads on with no trusted quorum answers a read only once a majority
acknowledged a heartbeat round of its term, its beats reaching the voters it suspects as well
(`Raft::active`); a lease added later must rest on such an acknowledgment, never on the role
(`a_leader_left_no_quorum_answers_no_read_without_a_quorums_acknowledgement`: a leader cut off while
its voters elected another and committed a write answered no read, and followed once it heard
them). A leader cut off from every voter leads on in its term, as a Raft leader does until a later
term reaches it ("if a candidate or leader discovers that its term is out of date, it immediately
reverts to follower state", §3.3): it commits nothing, its reads wait for answers that do not come,
and its owner's asks of it time out where a step-down refused them at once, while a voter that can
be elected without it is elected. A read whose round a cut lost is asked again at the leader's next
beat, where a step-down let it go unanswered: hyper-durable's simulation now settles only once every
leader has answered the reads it took, where it had settled at the first moment its write was
applied everywhere, which can come before that beat. It sends one order an expected election at
most while it is left no quorum, as a stepped-down member did. The detector's configuration still
charges every mistake an election (§2.2), now an upper bound where a mistake can produce no leader.

The evidence (mantle serve-cell `abef6120`, CI's busy shape: ubuntu-24.04, the tests on CPUs 0–1
beside two busy loops; the roll test failed about one round in eight). At the third stop of a roll,
leader L, restarted 4 s before, suspected F, the one other live voter, three times in 1.7 s while
their QUIC connection stayed up; each time `Raft::suspect` found no trusted quorum and L stepped down
with no heir it trusted, leading nothing, and was elected again at the next term 150–250 ms later
(terms 5 to 9). At the first stop, two members had suspected each other since 250 ms after their links
keyed, neither suspicion withdrawn; once the third voter stopped, each leader lost its trusted quorum
the moment it suspected the stopped voter, its heir won by the stepped-down leader's vote and stepped
down in turn within 7–20 ms, each follower campaigning at once, and terms went 3 to 8 in about
100 ms. The detector plans such mistakes: `configure_arrivals` on that host's lateness (mean 5 ms,
deviation 40 ms, a mature history; `G` 1 ms, floor 10 ms) recurs one per pair, at `T_E` of 100 and
300 ms, every 2.1 and 4.8 s at an MTBF of 2 s, 7 and 16 s at 10 s, 27 and 60 s at a minute, 145 and
318 s at ten minutes, 518 and 1,102 s at an hour, 4,237 and 8,256 s at a day; a young link (`m` about
60) three to five times as often, and a node started on no history (`Exposure::new()`) has an MTBF of
twice a few seconds just after a restart. With exactly a quorum of live voters each mistake between
the two cost the group its leader. Tests (`tests/suspicion.rs`, each red on `313ada8` and on
`af01c51`):
`a_leader_that_suspects_its_one_live_voter_while_the_third_is_stopped_leads_on` (the third stop: three
mistakes, each longer than a round, a draw and two expected elections, a write taken and committed
during each, the order given and declined; red at the first, member 1 a follower at 10 ms),
`voters_that_suspect_each_other_for_good_keep_their_leader_once_the_third_is_stopped` (the first
stop; red, member 1 a follower at 19.0 ms), and
`a_leader_without_a_trusted_quorum_beats_the_voters_it_suspects`. The rules the old step-down tests
stated are restated (`a_leader_is_left_no_quorum_when_its_detectors_suspect_a_majority_of_either_half`,
`a_leader_left_no_quorum_hands_over_to_a_voter_elected_without_it`,
`a_leader_that_suspects_every_voter_for_less_than_a_round_leads_on`).

The model (`docs/models/Suspicion.tla`, its Rust mirror `crates/hyper-check/tests/suspicion.rs`,
`docs/models/README.md`). The rules alone, with detectors wrong at any time: three voters, the third
stopped, three terms, 11,376 states, and every group settled on a leader keeps it and its term
(`Stable`) with one leader a term and no pre-candidate asking where it could not be elected without
those it suspects; every voter up, two terms, 1,306,432 states, one leader a term. Each part of the
rule taken out is refused: the step-down before it and an unconditional order lose a settled
leader, and a pre-candidate that asks on asks with no quorum to win by. Two claims are refused, so
the scopes reach what they are for: a settled leader its detectors leave no quorum, and, with every
voter up, a candidate a conditional order made granted a quorum, the hand-over of a leader that
hears none of its voters. TLC checks the same configurations in CI's model job, part `suspicion`.

**A voter's stop announced** (2026-10-25, asked by mantle). mantle's roll holds that once both
remaining voters of a range name its new leader, neither says the range has no leader until the
stopped node is back, and holds it by the rules, not by the odds. A stop was detected as any silence
is: the stopped run was trusted until its freshness point passed, the detector's margin after its
last heartbeat, and a remaining voter that wrongly suspected its leader meanwhile counted the
stopped voter in a quorum it trusted, asked for pre-votes and dropped its leader's messages, naming
no leader. Each step is what the rules allow with every voter up, so only taking the stopped voter
out closes it. A peer that takes the stopping heartbeat (§2.8, "A stop announced") now suspects the
run at once and until its successor's first heartbeat, and its owner tells each core it shares a
group with that the member stopped (`Change::Stopped`, `RawNode::stopped`), from which the degraded
group's rule above applies. The stopping node may still run its members while it closes (mantle's
announcement goes a turn before its connections close), and what it sent before may arrive after: an
order its leader sent it before taking the announcement makes it campaign, forced, and its request,
which no lease refuses, would take the leader to its term. So a member that took the announcement
drops the stopping member's requests for votes, of any term, forced or not, and whatever it sends of
a later term than its own, orders it to campaign never, and beats on no account of it, until its
node is heard again (`Raft::drops`, `Raft::hand_over`, `Raft::active`). Dropped as lost messages
are, they cost Raft's safety nothing; its run is ending, so they cost the group no election it could
win. Tests: `a_stop_announced_is_suspected_at_its_arrival_and_its_run_never_trusted_again`
(hyper-liveness; on the code before, node 1 held node 3 trusted to 8,585,804,112 ns, past the
announcement's arrival at 8,342,860,603 ns: the macOS world's first seed),
`a_voters_announced_stop_leaves_no_window_for_a_wrong_suspicion` (hyper-durable, liveness and
replicas on one clock, 64 seeds: before, the follower told its leader is suspected left it, a
pre-candidate naming no leader, at the first seed) and
`a_member_whose_stop_was_announced_takes_no_leader_from_its_group` (hyper-raft: without the drops
and the heir rule, the leader ended a follower in term 3, from term 1). The model's `stop`
configuration (`docs/models/README.md`) has every voter up and the third leaving at any time, what
it sent arriving after it stops, each remaining voter taking the announcement at any time, and the
detectors wrong at any time: from the moment both took the announcement and follow one leader in its
term, they keep it (5,454,016 states, TLC's count the mirror's). Detected as a silence and claimed
from the stop, it is refused at the window (`SuspicionStopUnannounced.cfg`); with the announcement
taken as a suspicion alone, at the stopping voter's forced campaign (`SuspicionStopNoDrop.cfg`).

What the rule claims, and what it leaves to the owner. It holds from the moment both remaining
voters have taken the announcement. Before that the group is whole, or its stopped voter dead but
trusted, and Raft's rules for a whole group stand: a follower that wrongly suspects its leader asks
for votes, and names no leader while it asks, whatever the stopping voter grants. An owner that
announces as its stop's last act, after it handed over what it led, has the claim from the
announcement's arrival, and the stretch from each handover to it is the whole group's. One that
announces first, its members still running, and hands over once each peer answered
(`Liveness::stop_taken`, §2.8), gives each group the degraded group's rule before its new leader is
named: the stopping member's transfers are still taken (an order of its own term is no later term),
its followers, which suspect it, move the lead themselves where a transfer does not, and its own
member learns the new leader from the transferee's first append of its term, which a leader sends
every member, suspected or not (`Raft::bcast_append`); the stop drops only what the stopping member
sends of a later term, and its answers to that append are of the same term. A leader beats on no
suspected member's account while it trusts a quorum, so an append to the stopping member that its
transport loses is sent again only with the leader's next round or write; an owner that would not
rest on the transport may count a group handed once its member no longer leads in a later term than
the one it handed over in, which an answer to any message it sends of its older term tells it, a
transfer asked again among them. The model's `handed` configuration has the stopping voter leading,
its announcement taken by each remaining voter at any time, and its transfer made only once both
took it: from the moment it handed over and both follow one leader in its term, they keep it; made
at any time, it is refused (`SuspicionStopUnwaited.cfg`). A wait the owner ends early, a peer
suspected rather than answered, gives no such moment for that peer's groups: suspected by the
stopping node, it may still trust it.

**Time** is the owner's monotonic clock in nanoseconds, a `u64`, for the core, the durable shell
(`Replica::drive`, `deadline`, `Driven::wake` and `flushed`) and hyper-liveness alike. The core
must not read a clock, so it takes a number; a `std::time::Instant` has no value of its own a
simulated world can make without reading the host's clock, and each crate that took one anchored on
`Instant::now()` in its tests. One integer type across the sans-io crates lets one simulated clock
drive them all (`docs/sim.md`), and an owner with an `Instant` converts at its edge, once.

**The law's latency counts the candidate's flush.** hyper-durable's processes found it: two voters
whose vote flush was two orders of magnitude past the path's one-way delay split round after round
(terms in the thousands, no leader), because a candidate's request leaves only once its term and
vote are durable, and the other, turning to campaign in that time, had voted for itself before the
request reached it. Ongaro's model has the request leave at once; with durable votes the split's
latency is the path's delay and the flush, which `Ballot::latency` now is. The core's own
schedules persist at once and never saw it.

**Driven by hyper-liveness (L-3).** `crates/hyper-durable`'s owner keeps each replica's node pairs
attached to the node's stream from its configuration (`Owner::pairs`), takes each `Change` to every
replica with a member on that node (`Owner::believe`: `suspect`, `trust`, and `restarted` for
`Change::Restarted`; a fenced replica reopened is told the stream's beliefs,
`Replica::believe_all`), derives each group's timing by this law from what the stream measured, its
echoed round trips, mean flush and granularity (`Replica::measure`, `Owner::measure`), charges every
pair the mean `T_E` of the groups it shares (`Liveness::set_election`), and hands the stream each
replica's durable writes as its flush proof (`Driven::flushed`). Every pair, not only the leaders':
a mistake about any member costs its group an election at most (a follower that suspects its leader
campaigns, a leader that suspects too many followers steps down), and a pair never charged never
configured, so a leader's detectors of its followers, which check-quorum reads, judged nothing.
Held to it in `crates/hyper-durable/tests/liveness.rs`, three nodes on one simulated clock with
seeded delays, flushes and wake lateness, 1,000 seeds (64 in the gates): a group elects from nothing,
sends no Raft message while idle but after a detector's change (2,150 over 7,146 changes), its
leader's node killed, every survivor suspects it within the bound the suspicion states and the
survivors elect and commit, and the killed node started again on its store, a new run of its
stream, every survivor's stream reports its restart to its core and the node catches up; and,
in a second test, the leader's node killed as soon as the group elects it, before any survivor's
link to it has evidence of its own, every survivor suspects it and the survivors elect and commit
(`a_leader_killed_before_its_links_have_evidence_is_replaced`: over the 1,000 seeds replaced
within 855 ms of the kill at the most, against 243.8 s judged by the pool alone, §2.8). The quiet
period its waits use is the stream's own: the longest `η + α` in force (`PairReport::freshness`,
which counts an interval asked and not yet taken) or, for a pair no margin judges, the interval its
heartbeats come at (`PairReport::interval`), the election's span and rounds, a flush and a network
round.

What the first form of this wiring found of the stream, each closed in hyper-liveness (§2.8):
- **A link could stay unconfigured for good.** The receiver asked a longer interval only once its
  estimator configured, and until it asked the sender sent at its floor; where the heartbeats at the
  floor were too correlated for `τ_int` to be measured (item 6), or the floor itself moved with
  each stall of the flushes it is the mean of, so that the estimator started again at each move, the
  link was refused for as long as either lasted. In this test, seed 0, one node's link to another
  took 3,000,000 heartbeats unconfigured; in hyper-durable-e2e's processes on this machine, both
  followers' links to one member took 2,700 each. Closed at both causes: the floor is followed up
  at once and down only once its flushes have doubled, and a link that refuses for want of `τ_int`
  waits at its interval for a longer level (§2.8, "The interval the evidence needs"; it once asked
  the interval its levels said its heartbeats would be independent at, which a stall's burst drove
  to seconds); meanwhile it is judged by its node's pool, and a peer never heard from is judged from
  the attach.
- **A new run was not surfaced.** Now `Change::Restarted`, to the core's `restarted`.
- **The pool** of item 10: built (§2.8).
- **A false suspicion at every move the receiver asked.** Found once the intervals moved: a
  receiver that asked a longer interval suspected its peer at the old spacing (§2.8, "A moved
  interval"); the receiver now expects the move.
- **A link that stopped before its evidence waited on its sibling's interval.** Found by the
  Windows E2E: with three members a survivor's pool is fed by its one live link, which, once
  configured, asks its best interval, seconds on Windows, so the dead leader's pair stayed
  unjudged, trusted, for minutes, and its survivor refused the other's pre-vote. The young link is
  now judged by the widest of what its node measured, the pool's and its configured links' (§2.8,
  "Judged before its own evidence").
- **Its kill test killed during a mistake.** Seed 26 of
  `a_killed_peer_is_suspected_within_the_stated_bound` killed the victim while a survivor suspected
  it by a mistake; the test now kills once every survivor trusts the victim. In this test, likewise,
  a suspicion held from before the kill is not one the kill's bound applies to (seed 607).

**On real detectors** (L-4's harness half, `crates/hyper-durable-e2e`). Each member process runs
the stream itself, wired as the owner wires it for one replica: heartbeats travel as the harness's
datagrams, stamped when read (as hyper-tokio stamps where the kernel cannot, item 5); the stream's
own writes go to a group of their own on the member's log, on the same device, so a disk that stops
stops the heartbeats with it. The test tells no member what to believe and derives nothing: its
period measurement, its 95/95 tolerance bounds and its count caps are gone. It waits on facts and
goes on while the group moves — any member's term, commit, applied index, last index or restarts
seen, or, while a member has a pair no margin judges, the heartbeats it has taken — and gives up
after a quiet period of the members' own law (the longest `η + α` any member states, or the longest
interval at which a pair no margin judges takes heartbeats, since the wait goes on while those
move; its election's span and three rounds; an ask's three), never less than its own
retransmission timeout (RFC 6298:
one second before a round trip is measured and never less after, §2.1, §2.4). Quiet is only time in
which the test heard every member, by hyper-raft-e2e's rule, one module both harnesses' waits keep
(`hyper_raft_e2e::quiet`; "The same rule in the other harnesses", below). An ask is resent at
that timeout, and an operation asked again waits twice as long as the ask before, to sixty seconds
(RFC 6298 §5.5, §2.5; "A member stopped while the others' writes are slow", below). A member just
started is waited on while its process runs. Its count bounds are the
protocol's: a member passes each durability point at least once for each turn of writes it takes
(the most a turn takes, `max_pending + voters + 1`), so a target that has not stopped after that
many answered writes is a failure. New scenarios: a stalled disk (the member's file stops
completing flushes, so its heartbeats stop; every other member suspects it and the group elects
without it), devices held while the survivors of a stalled leader elect, a member stopped (both
below), and, at every restart, every member that heard the last run and shares a group with the
restarted one reports the restart its stream saw. A member waits for its datagrams by a peek and
takes them without waiting, for a receive that times out on Windows can lose the datagram arriving
as it does, which lost the test's asks on the windows-11-arm runner (`docs/raft.md`, "The harness's
receive"). A wait that gives up prints why, what its looks saw, and each member's last report (its
suspicions, the peers heard, its unjudged pairs and the longest interval they take heartbeats at,
heartbeats taken, stated detection, span and round, the time it has had a write of its log out, how
long its oldest write still out has been, its longest write and its longest time between two reads
of its socket) with the quiet period in force. The member's shell writes its commit
alone at the first moment no write is out (`Settings::quiet` zero): an owner woken by events has no
period. Measured in `docs/benchmarks.md`, "hyper-durable-e2e on its own detectors" and "A link
younger than its evidence" (the stalled member's scenarios, 0.7–112 s on main across the six
targets, 0.3–18.8 s with a young link judged by what its node measured).

hyper-raft-e2e's members (`crates/hyper-raft-e2e`, a `RawNode` over a file log of the harness's
own) run the same wiring on the core directly: `Config::elections = Suspicion` with pre-vote and
check-quorum, the pairs attached from the configuration (each told to the core as the stream
believes it when attached, as hyper-durable's `Owner::pairs` tells a replica), each `Change`
taken to `suspect`, `trust` or `restarted`, its run (`Settings::run`) the count of its starts kept
beside its log and raised before its stream's first heartbeat (`src/run.rs`, which hyper-durable-e2e's
members share; §2.8, "A restart"), the timing derived by this law from the stream's
echoed round trips, mean flush and granularity (`stream::timing`, as `Replica::measure` derives
it) and every pair charged the span's `T_E`, each log write handed to the stream as a flush proof,
and, where the group wrote none in time, the log's hard state written again and flushed on the
same file (`Wal::prove`). The member wakes at the earlier of the core's deadline and the
stream's, waiting by a peek and taking without waiting as hyper-durable-e2e's members do; a member
cut off drops its heartbeats with its Raft messages. Its test is hyper-durable-e2e's in shape: no
tick, no `--tick-ms`, no 95/95 bounds of a flush, a datagram or a wake, no count of elections per
wait or per run; waits go on while any member's term, commit, applied index, last index or
restarts seen moves (or, while a pair is unjudged, its heartbeats), and fail once a quiet period of
the members' stated law passes with nothing moved (the longer of a member's stated detection and
an unjudged pair's interval, then its election's span and rounds and an ask's, never below RFC
6298's one second). Quiet is time in which the test saw the group and nothing moved: a look begun
before the period ended counts as movement unseen; a look in which a member did not answer decides
nothing (its answer after counts as movement); and the time the members report their one thread
spent in their logs' writes since the watch last heard them extends the watch by the most any one
spent. A member's silence is excused only as far as the members' own measures go: the longest one
write of a log any member has reported (or the stall the test ordered) and the quiet period,
against its silence counted from the sending of its first unanswered ask to the sending of its
latest (a lost ask costs the test the time it waited, not the member). Past it a wait for a fact of
every member's own (what each applied, a line one prints) fails at once, naming the member, with
the group's state; a wait for what the group answers through whichever members lead (a write, a
read, a leader) waits on it no longer, goes on while the members heard move, and fails naming it
once they are quiet (`Waits`, below). `member-stopped` stops a follower (`SIGSTOP` on Unix; on
Windows, which has no stop signal, the member holds its thread outside any write), lets the two
members up commit a write without it, and asserts the wait for it to apply the write fails naming
it, then lets it go and the group converges. An operation asked again after an ask went unanswered
waits twice as long as the ask before, to sixty seconds (RFC 6298 §5.5 and §2.5), so a commit
slower than one retransmission timeout is still answered. The rule is one module,
`hyper_raft_e2e::quiet`, which hyper-durable-e2e's and hyper-multilog-e2e's waits keep as well. The partition is also seen by the
detectors: the member cut off suspects every other and every other suspects it. Its bounds stay the
scenario's: the keys it writes, the asks it keeps waiting, and a log of one entry a write and one a
term, for a leader proposes no write its log already holds and each term's leader appends one
empty entry; and every report holds the member to its bookkeeping: each write it keeps waiting has
an entry above what it applied in the log of the term it leads (`stray`, asserted zero). A phase
writes one entry more than an append carries on the platform's datagram, so a member that missed
one catches up over more than one append. Measured in `docs/benchmarks.md`, "End to end".

**The stall it found, and its cause.** About one run in forty on Linux in Docker stopped with the
group judged stuck while the test still had writes to land; once a dump was printed, the group a
look later was healthy and idle, its leader having taken none of the writes resent to it. The
cause was the test's, not the group's. A member's one thread answers nothing while it is in a
write of its log; on Docker Desktop's virtual machine, whose disk is one file on the host shared
by every container, a flush took up to 1.8 s, the same 1,807 ms on members of groups in different
containers at once (each member's longest time between two reads of its socket was its longest
flush, to within a millisecond, whenever that flush passed half a second): the device held them all
together; macOS's own disk, under that load, held one flush 1.9 s. The test then heard no one (the
last look before one failure was empty), its quiet period (one second, RTO's floor, above the
law's) passed with nothing seen to move, and it called the group stuck; the group was waiting on
its device, and went on with it. The bookkeeping lead (a write kept waiting
that no apply would answer) was checked and is not it: the invariant never broke in any run. The
fix is the rule above, which counts as quiet only time in which the test saw the group. The
`stalled-devices` scenario holds it: every member's device answers no flush for the quiet period in
force and two looks' worth of retransmission timeouts, a write is sent into the stall, and the test
waits for every member to apply it. Under the old rule the test failed there with the same empty
last look in each of five runs on macOS; under the new it waited through the silence and the write
committed once the devices went on, in each of five.

**The same rule in the other harnesses.** Two more harnesses called silence quiet as
hyper-raft-e2e's had, each failing on CI once in a way a re-run passed:
- **hyper-durable-e2e.** `stall-leader` on ubuntu-24.04 ("a write was never answered; quiet 1s": the
  stalled leader's two survivors heard a moment before, in term 4 with no leader, nothing moved for
  a second) and `stall-follower` on windows-11-arm ("the stalled member was not suspected by every
  other; quiet 1s": every pair still unjudged, the two members up last heard 1.01 s before). Its
  waits now keep hyper-raft-e2e's rule, moved where both harnesses read it
  (`hyper_raft_e2e::quiet`), with its heartbeat framing (`hyper_raft_e2e::stream`), its run's record
  (`hyper_raft_e2e::run`) and its parent watch and hold (`hyper_raft_e2e::parent`). Its members'
  threads do no write of their own (the log's threads do), so a member held in a write still
  answers: the fault file held every member's flushes seven seconds (`file::hold_flushes`, ordered
  by `hyper_raft_e2e::stream::put_stall`) and each answered every look within 120 µs, its longest
  time between two reads of its socket 7 ms, while its group moved nothing through it. The time a
  member reports in its writes is therefore the time it had a write of its log out, the replica's or
  the stream's, measured at its turns, which on macOS ran to 37–90 % of a scenario's (the stream's
  own writes every `η`). Since a write that never ends would extend the watch for good, a member
  heard with its oldest write out past the members' longest write (or the hold the test ordered) and
  the quiet period ends the wait, named (`Stuck::Held`), as a silent one does, its write's time
  counted less the timeout a look waits for an answer, as a silent member's silence is: on CI's
  windows-2025 every member of a fresh group had its first writes out 1.0–1.3 s while the longest
  any had finished took 154 ms, which the bound without the timeout called held. The members' longest
  write is learned only from writes that finished, so the first write a busy device slows past
  every one before it was still called held: at load averages of 50 to 100, other processes' builds
  on the same disk, `stalled-devices` failed once in twenty with all three members' writes out
  2.1 s together against a 97 ms longest write (2026-10-04, before any hold), and once with a
  follower's write out 9.0 s past its 7 s hold. A slow device and a stuck member look alike to that
  rule and not to the device: before a member is judged silent, the test flushes a file of its own
  on the members' device with their flush (`hyper_raft_e2e::device::Probe`) and its time joins the
  excuse. A member with a write in progress is not judged by any other flush: one write on a
  contended device, its thread competing for the CPU, stays out for seconds while another returns at
  once. `kill-durable-leader` at load 60 to 78 (2026-10-04) held single writes out 1.3 to 3.5 s while
  the longest any member had finished took 83 ms and the test's own flush was faster still, which
  the rule that judged a write by the test's flush called held. Twelve runs at load 60 to 65 passed
  only because no write outran it. A write in progress is the kernel's until the kernel's own bound
  on a flush passes, and past that it is held. The
  test's stalls are made inside a member's process (`FaultFile`), so an injected stall still fails
  named; a device that answers no flush of the test's within the kernel's own bound on a flush, 60 s
  (Linux's SCSI disk driver: `SD_TIMEOUT` 30 s × `SD_FLUSH_TIMEOUT_MULTIPLIER` 2; its NVMe driver's
  `nvme_io_timeout`, 30 s), has failed, and the wait says so (`Stuck::Device`). A fact no longer
  holds of a member that did not answer: the stalled member's suspicion and a restart's report were
  true of a look that heard no one. `stalled-devices` (the leader's disk stalled, the survivors'
  devices held the quiet period and two looks' timeouts, 7 s, as they elect, once every pair is
  judged) failed under the old rule in 3 of 3 runs on macOS with CI's message, the survivors heard
  14–88 µs before, each suspecting the other and the leader, and passes under the new;
  `member-stopped` (`SIGSTOP`; on Windows the member holds its thread until released over stdin)
  fails the wait naming the stopped member after 2.0–3.0 s of its silence against 1.04–1.05 s
  excused, then converges. CI's windows-11-arm form, the survivors silent while the test waits, was
  reproduced by a helper that stopped one of them 2.5 s during stall-follower's wait (not
  committed): 5 of 5 failed under the old rule with CI's message, its last report 1.0–2.0 s old, and
  5 of 5 passed under the new. Held on young links, the survivors trusted the stalled leader 44 s: a
  link younger than its evidence, its heartbeats stopped by the hold, is judged only once its node's
  links have evidence again (§2.8), so the scenario holds once every pair is judged.
- **hyper-liveness's process test.** The young victim's test,
  `a_node_killed_in_its_first_heartbeats_is_suspected_once_a_sibling_has_its_evidence`, on
  windows-2025 ("the victim heard every peer: nothing moved for 1s", every member with a flush in
  flight, its longest 372–467 ms; CI run 37104550192, its first attempt). A member's heartbeats wait
  on its flushes: its first, proved by a first flush of 372–467 ms, were refused by peers whose own
  wakes had not yet measured their timers (`Refusal::Unmeasured`), and the next waited a floor and a
  second flush, so the first heartbeat taken came about three flushes in, past one quiet second,
  through flushes each begun after the quiet period did, which the old rule excused only for a flush
  begun before it (and waited on without bound). Its members push lines rather than answer asks, so
  the rule is brought there in those terms. A member's line is due once its statement period (its
  shortest interval, its floor before any) and its wakes' lateness have passed since its latest, and
  it now states one at each flush completed; a line past its due by a retransmission timeout, the
  time an E2E harness waits for an answer, is a member unheard: in a write, held, or not scheduled.
  A check while a member is unheard decides nothing, and its line after counts as movement; a check
  is a look: a member whose line is past its due when it begins, not yet by that timeout, is awaited
  once, for that line or that timeout, as an ask waits for its answer, so a check ends within a
  timeout of its beginning; the time each member's writes took since the last check (its run's
  record, kept durably before its stream sent anything, then its flushes) extends the wait by the
  most any member took; and a member silent past its due by more than the longest write any member
  stated and the quiet period ends the wait, named, whatever else moves (`Stuck::Silent`). A member
  that has stated nothing yet is still waited on while its process runs. With every flush held 450
  ms more by the member's device thread (the flushes CI's runner took; not committed), the
  young-victim test failed under the old rule in 3 of 3 runs on macOS as on CI ("nothing moved for
  1s", every member with a flush in flight, its longest 459–468 ms), and with 1.2 s more in 2 of 2
  ("nothing moved for 2.4 s", once waiting on a first flush); under the new it passed 3 of 3 and 2
  of 2, in 43–78 s and 75–197 s, the victim noticed dead 28–193 s after the kill at that pace of
  flushes. A new test stops a member once every pair is configured (`SIGSTOP`, the stop taken from
  the system's word that the process stopped, `ps`'s state `T`; on Windows it holds its thread until
  a byte comes on its standard input, and says when it holds): the wait for a line only it can state
  fails naming it, and let go, its first line awaited while its process runs (what it stated before
  it stopped is no word of it since), it is trusted again. A member's silence counts only time the
  supervisor listened for lines, as an E2E harness's lost ask costs the test and not the member:
  the supervisor reads every line already come before it judges, waits for a line no longer than
  it must listen before the first member would be silent past the excuse, and is deaf from when a
  wait for a line ends (or the time it asked to end, if it woke past it) to when the next begins,
  lines that come meanwhile waiting unread. Counted against the wall clock, its own lag was the
  members': in Docker's virtual machine (four CPUs and four busy loops, eight more in a container
  beside, every line traced to the run's file) 9 of 40 runs failed `Stuck::Silent` with every
  member's latest line 2.08–2.26 s old at once, where the rule before passed 40 of 40 beside it, and
  a supervisor held three seconds once every member had stated (a scratch hold, not committed)
  failed 5 of 5 that way on macOS; counted as listened, the held supervisor passes 5 of 5, deaf
  3.01 s at most, and beside the same load 40 of 40 passed, the supervisor deaf up to 6.08 s at
  once (`docs/benchmarks.md`, "Quiet only while every member is heard").
- **hyper-durable-e2e's `kill`, no `G` where messages end the waits** (2026-10-03, over
  `dc42e0e`). In Docker's Linux, one scenario a run failed at one, two and four CPUs ("a write was
  never answered" or "the stalled member was not suspected by every other"; "nothing moved for 1s"),
  each time with a member at its start that had taken no heartbeat, its pairs unjudged. The owners
  reported to the stream only the waits their deadline ended, as `on_wait` asked (§2.4). The test
  asks each member for its report back to back, and on the VM's 1 ms tick a timer ends a wait
  0.12 ms to past 1 ms late (`worlds::LINUX_TIMER`), so nearly every wait for the stream's wake
  ended on an ask, before or past its deadline. With no wait counted, `G` stayed unmeasured, and the
  stream refuses every heartbeat until it is measured (`Refusal::Unmeasured`: the estimator's ring
  and window are `G`'s): nothing taken, nothing judged, no timing derived, no campaign. A diagnostic
  build (counters in the member, not committed) ran the test three times at two CPUs and failed all
  three (`stall-leader`, `stalled-devices`, `flush-leader`): 11 of 59 member processes went a second
  or more without `G`, one through 21,901 waits for its wake, none of them ended on its timer, and
  the runs refused 4,020, 2,575 and 2,370 heartbeats as unmeasured. On main every poll past a wake
  was a sample. A wait the owner began before the wake and that ended at or past it, whatever ended
  it, now counts (§2.4): the E2E members report it as the wait ends, before what it brought is fed
  (`receive_until`), the process test's member likewise, and the simulation's owner reports a wait
  an arrival or a completion ended past its wake. With it the same build passed three runs of
  three, `G` measured a median 108–143 ms into a member's start, 51, 9 and 18 heartbeats refused in
  all (`docs/benchmarks.md`, "`G` from every wait that reached its wake").
- **The E2E members polled their streams past what they had read** (2026-10-03, over `09e8316`).
  hyper-raft-e2e's `cluster` on that head, once in Docker's Linux at each of four, two and one CPUs
  beside main's runs, counted 465 and 392 suspicions in `stalled-devices` at four and two CPUs,
  against main's 19 and 124, and the leader killed in `leader-killed` was in term 19 and 29, against
  main's 9 and 13. Both members polled the stream at the top of their loop, after their drive, which
  a write of the log holds as long as the device takes, and again after a drain that a turn's budget
  may have cut with datagrams left. `Liveness::poll` asks that every datagram stamped before the
  time it is polled at be fed first (§2.8): stamped as they were read (main), unread heartbeats had
  no stamp yet and the rule held of itself; stamped by the kernel (`dc42e0e`), a heartbeat that came
  in time and sat unread was a suspicion. A scratch diagnostic on macOS (prints in the member, not
  committed) showed the suspicions told 113–203 ms after the member's last drain, the next heartbeat
  taken stamped before the suspicion's point. The members now read the clock, drain the socket, and
  poll at that clock only when the drain emptied it; a drain cut at its budget polls nothing, and
  the next that empties the socket does. Each member counts the suspicions it told while a heartbeat
  stamped before their point sat unread, found as that heartbeat is taken (`Report::unread`), and
  both tests hold every report's count to zero, exactly. On `09e8316`'s loops the count failed both
  tests on macOS in `member-stopped`: 35 in hyper-raft-e2e's member stopped 3 s, 4 in
  hyper-durable-e2e's; with the loops so, both tests passed whole, every count zero.
- **A member stopped while the others' writes are slow** (2026-10-16; CI's ubuntu-24.04, run
  37152765895 on `36e01cd`). hyper-durable-e2e's `member-stopped` failed "the two members up took
  no write": member 1 stopped, members 2 and 3 went through three elections to term 5 (3 leading,
  commit 7) with writes of 597 and 741 ms against detections of 54 and 107 ms, and the write they
  were committing was given up when the stopped member's silence reached 3.08 s against 2.88 s
  excused. Two rules of the harness, not of the group, decided it. A member silent past its excuse
  ended every wait at once, whatever else moved, though the write needed only the two members up,
  which were moving. And every ask waited one second, the operation then asked again with a new
  ask, so a commit that takes longer than a second, as one does through writes of that length, was
  never answered: each answer came after its ask was given up. A scratch fault (not committed)
  holds every flush of the two members up 741 and 597 ms more from the stop on: on `main` the
  scenario failed 3 of 3 with CI's message on macOS, with no election, the write in both members'
  logs and not yet committed when the wait gave up, the longest write 2.4–2.5 s. With only the first
  rule changed the write was never answered: the leader committed it 29 times more in 85 s, an
  entry an ask, each answer after its ask had given up. Now a member silent past its excuse ends at once only a wait for a fact of every
  member's own (`Waits::OnEvery`: what each applied, a line one prints); a wait for what the group
  answers through whichever members lead (`Waits::OnGroup`: a write, a read, a leader) waits on it
  no longer, goes on while the members heard move, and fails naming it once they are quiet. An
  operation asked again waits twice as long as its ask before (RFC 6298 §5.5, "back off the timer"),
  to sixty seconds, the least maximum §2.5 allows (`quiet::backoff`), and a member's silence runs
  between the sendings of its asks, whatever each waited. With both, under the same fault the
  scenario passed 2 of 2 with the links young at the stop (the write answered in 11.1 and 16.3 s,
  asked three and four times), and 2 of 2 with every pair judged before it (the write answered in
  26 and 91 s). With every pair judged, the two members elected again and again: from term 4 to 6
  and to 11 in the two runs, and to 13 in a third under the first rule, each new leader's writes
  suspected in turn until their detectors had the device's evidence (detection from 0.4–0.7 s to
  7–17 s); every election moved the group, so no wait went quiet. With the links young at the stop,
  none had configured 390 s on under that fault (216 heartbeats taken), and no member suspected
  another: with the leader stopped instead, the two members up suspected no one and elected no one
  in 291 s. The simulation puts the time to configure at 257–618 s after such a slowdown, against
  74–198 s for a device that slow from the start (the open defect in `docs/STATUS.md`).

**What the runs measured of the detectors** (every scenario prints, for each member, its floors,
longest flush and longest time between two reads of its socket, and for each pair what the
configurator was fed, the detector in force and its suspicions against Theorem 7's allowance,
`PairReport::allowance`). The runs are `docs/benchmarks.md`'s, "End to end", on `c4530be`: ten on
macOS under load 25–66 from other sessions and Docker's Linux runs beside them, and fifty in
Docker's Linux at four, two and one CPUs with as many busy loops (the virtual machine's load
4.0–11.0). Of macOS's 760 pairs 608 were configured (`own`), 52 judged by their node's pool and 100
still unjudged when their scenario ended; of Linux's 3,800, 3,398, 168 and 234. Over the configured
pairs, macOS first:
- **Floors.** In the scenarios without a stall or a stop, `G` 0.06–11.4 ms (median 1.6–6.8 ms by
  scenario) on macOS and 0.2–11.3 ms (median 1.5–3.5 ms) on Linux; `E[flush]` 3.7–20.3 ms (median
  9.6–13.5 ms; `F_FULLFSYNC`) and 0.35–19.5 ms (median 0.8–1.2 ms); so the sender's floor
  `E[flush] + G` near 20 ms on macOS and 4 ms on Linux. The expected election `T_E` charged to every
  pair, where a member's law was derived, 30–155 ms (median 61–99 ms) and 3.3–217 ms (median
  19–51 ms).
- **`G` takes in the owner's own stalls.** `G` is the mean lateness of every wake the stream asked
  (`hyper_timing::Wakes::granularity`), and a wake that falls while the member's one thread is in a
  flush comes late by the rest of the flush. The stall `stalled-devices` orders took `G` to 32–65 ms
  on macOS (median 45 ms) and 15–76 ms on Linux (median 29 ms), against medians of 5.4 ms and
  2.6 ms in commits-3; a member stopped took its own to 30–62 ms on macOS and 9.5–47 ms on Linux,
  its peers' staying at 0.9–8 ms. The sender's floor follows `G`, and a sender's interval follows
  its floor up and not down (§2.9, "Every link judged"). In one run over `ecbf071`, of a set
  `docs/benchmarks.md` does not count (two matrices ran at once in the virtual machine),
  stalled-devices' members ended with `G` 4.8–7.4 s, every pair unjudged after 12–18 heartbeats
  sent each in the scenario's 94 s, and the quiet period their law stated before the test's order
  was 76 s, so the test ordered a stall of 82 s, and waited it out.
- **What the pairs measured.** `p_L` 0.9–24 % (median 6–8 % by scenario) on macOS, 67 % on one pair
  through the ordered stall, and 0.6–87 % (median 23–45 %) on Linux, where 1,121 of the 3,398
  configured pairs were fed more than 40 %; none of it refused for its proof. Most of it is not the
  link's: the stream numbers each heartbeat slot, and a sender held past its slots (in a flush, or
  unscheduled) skips them, which its receiver counts as lost. From each pair's two ends, one minus
  what the receiver took over what the sender sent, in commits-3, commits-5, stalled-devices and
  member-stopped, is 0.4–12.5 % (median 1.8–4.2 %) on macOS and 0.2–43 % (median 1.1–2.0 %) on
  Linux. `E(D)` enters the configurator as zero (the expected arrival absorbs the mean delay). The
  deviation of the prediction errors 3.3–22.5 ms on macOS and 0.1–37 ms on Linux (611 ms on
  stalled-devices, 1,020 ms on member-stopped).
- **What was configured.** `η` 7.3–121 ms (median 16–22 ms) and `α` 3.5–84 ms (median 10–14 ms) on
  macOS, `η` 0.36–385 ms (median 1.5–55 ms) and `α` 0–323 ms (median 0.6–50 ms) on Linux: mostly one
  heartbeat in the margin, so a single skipped slot is a suspicion. The mistake recurrence each
  detector promises, `η/β`, median 52–116 ms on macOS (11 ms–7.5 s) and 2–218 ms on Linux (0.4 ms
  to 28 s), shorter than an election in many pairs; the unavailability `U` it was chosen for exceeds
  1 (a model that charges more election time than there is time) in 312 of the 608 configured pairs
  on macOS and 1,475 of the 3,398 on Linux. On Linux 268 pairs were configured with `α = 0`, a
  detector that suspects at each expected arrival (`η` median 1.8 ms, its recurrence `η` itself: a
  mistake promised at every freshness point), fed `p_L` of 5–72 % (median 51 %), `U` median 6.1; on
  macOS one, the pair fed 67 % through the stall.
- **Mistakes against the allowance.** 2,846 suspicions against 26,424 allowed on macOS, 65,834
  against 446,673 on Linux. No pair's count refutes its allowance: the 95 % lower limit of every
  count (the Poisson score interval, as the hyper-swim test above judges) is below its `Σβ`. Four
  Linux pairs' counts passed `Σβ` itself: three counted the true suspicion of a member killed (2
  against 1.2, 3 against 2.2, 2 against 1.7), and one was of a pair whose ends were both up, 51
  against 39.6 (lower limit 38.8); none on macOS. The suspicions of commits-3 and commits-5 are all
  mistakes (no member is down or cut off there); the partition's include the true ones of and by
  the member cut off, and those of leader-killed, follower-restarts, all-killed and member-stopped
  the true ones of the members killed or stopped.
- **A member stopped and let go.** The heartbeats that waited in a socket's buffer through the stop
  are stamped as they are read (the kernel's stamps since, §2.8, "The echo"), so the round trips
  both ends measured took in the stop, and their
  law's `T_E` at the scenario's end stood at 0.06–1.5 s on its peers and 2.9–5.7 s on the member
  stopped on macOS, 0.01–2.1 s and 0.4–6.6 s on Linux.
The detectors keep their bound, and the bound is loose; the configurator, minimizing `U` with
elections this cheap and losses this high, accepts detectors that mistake many times a second, and
each mistake about a leader can cost an election (the leader's term at leader-killed's kill reached
22 on Linux and 2 on macOS, where the scenario's first election makes term 1). Nothing here was
tuned to hide it. What it asks is §3's items 1 and 3 of the configurator (the cost of a mistake
beyond `T_E`: a leader change moves every client), a loss estimate that tells a sender's skipped
slots from the link's, and a `G` that does not count the owner's own stalls as its timer's lateness.

**The model.** These rules only bring forward or refuse a campaign, or forget a leader, which is
volatile; the TLA+ model's `Elect` may be taken at any time with any quorum the log comparison
admits, so it needs no change (`docs/models/README.md`).

**Evidence.** `crates/hyper-raft/tests/suspicion.rs`, a group in time on one-way latencies: an idle
group sends nothing and is due for nothing for a simulated day; elections start only on suspicion;
the delay is the law's draw exactly, and every arming draws anew; split votes resolve, and each of
1,000 crashes of a five-voter leader splits its first round exactly when the law's event holds on
the delays its members armed (three of the four starting within the latency of the first), which
is predicted before the crash runs. No count is judged against a level: 99 first rounds split,
reported beside the law's expectation of 110.8 (`split` of `election_span` on the same latency and
round); how the draws spread over the span is the law's to show (hyper-timing). A withdrawn
suspicion cancels; pre-vote refused by members that trust the leader; step-down on a suspected
majority of either half of a joint configuration; hand-overs; a held member campaigns for nothing;
a restarted leader forgotten; a leader that beats while work is in flight and then sleeps.
`tests/pipeline.rs` runs the R-4 durability oracle with suspicion-driven elections at its four
settings, the fast track and the crash at every persistence step, its detectors right nine times in
ten about a member that is down or cut off and wrong one time in ten about one that is not
(`crates/hyper-raft/ORIGIN.md`, "L-2", has the counts).

### 2.10 Histograms for an owner's metrics

`Histogram` (`src/histogram.rs`) is what an owner's metrics keep of a latency in fixed room: a log's
flushes and group-commit waits (hyper-log's `LogStats`, `docs/durable.md` §13.1), and an owner's
queue, quorum and apply delays (focal's metrics view, F26). A value below eight nanoseconds has a
bucket of its own; from eight, each doubling `[2^e, 2^(e+1))` is cut into eight equal buckets:
bucket `8 + 8·(e − 3) + ((v >> (e − 3)) & 7)`, 496 buckets covering `u64`, 3,968 bytes. A bucket is
at most an eighth of its least value wide, so a value is placed within 12.5%. The precision is
focal's, from what the numbers are used for: its measured claims compare runs that differ by 10–30%,
and the smallest regression worth paging on is a quarter of p99, which at an eighth always lands a
bucket apart, where in `log2` buckets (a factor of two) it can sit in one.

A histogram counts, sums (saturating) and merges bucket by bucket, so an owner gathers several logs'
or owners' histograms without a second copy of the bucket arithmetic. A quantile is read by the
nearest rank as the largest value its bucket holds: the quantile is at most that, and less by an
eighth at most. A metrics page renders count, sum and fixed quantiles (p50, p90, p99, p99.9 and the
most), which keeps its cardinality fixed; tools read the raw buckets.

### 2.11 Hardening primitives: backoff, storm containment, SWIM extensions and corroboration

Additive, sans-io, zero-lock hardening primitives across `hyper-timing`, `hyper-swim` and
`hyper-liveness`, each caller-configured or derived from measured distributions with zero arbitrary
constants and full backward wire/source compatibility:

- **`hyper-timing` (`src/{backoff,retry_budget,fail_slow,folds}.rs`):**
  - `Exposure::node_time` exposes accumulated node-time exposure beside failure counts.
  - `backoff::{spread, decorrelated_jitter, jitter_retry_after}`: overflow-free 128-bit jittered
    backoff and server `retry_after` spacing bounded by caller-measured `G` or RTT (Brooker, AWS
    Architecture Blog 2015). `spread` is re-exported at `hyper_transport::spread`.
  - `retry_budget::{RetryBudget, RetryBudgetConfig, RetryBudgetError, RetryRefusal}` and
    `{CircuitBreaker, CircuitBreakerConfig, CircuitBreakerError, BreakerState, BreakerRefusal}`:
    allocation-free
    token-bucket retry amplification cap and per-peer `Closed -> Open -> HalfOpen` breaker driven
    strictly by caller `now: Instant`, with exponential or jittered open backoff (`on_failure`,
    `on_failure_jittered`).
  - `fail_slow::{FailSlowGrader, FailSlowConfig, FailSlowGrade, FailSlowSummary, FailSlowError}`:
    peer-median gray-failure grader (`Healthy -> Suspect -> Drain`, Gunawi et al., FAST 2018) with
    caller-configured integer ratios and hysteresis (`min_peers >= 3`), isolating single slow
    outliers while staying immune to uniform fleet-wide slowdowns.
- **`hyper-swim` (`src/{codec,detector,extension,membership}.rs`):**
  - Append-only `TAG_EXTEND = 7` via `codec::{SwimFrame, ExtendMessage, SwimFrameError}` with
    zero-alloc `encode_into`/`decode`, leaving `SwimMessage` (tags `1..=6`), `SwimWireError`,
    `TAG_ACK` and `OUTSTANDING = 3` byte-for-byte unchanged.
  - `Detector::set_extension_base` (default `1`), `Detector::extension_base` and
    `Detector::on_extend`: wires `ExtensionTracker`'s halving witnessed grants (totalling at most
    `1×` base) and accounts for `B = extension_base.max(1)` in `detection_bound()` as
    `(1 + B)(2m − 1) + 1` periods. `overloaded == true` always returns
    `ExtensionDecision::Denied(ExtensionDenial::Overloaded)` and marks the sender overloaded.
  - Zero-magic VOPR guards preserving measured `Wakes`/`G` and `condemn_pending()` local health:
    decoupled contiguous `pool_seq` so unanswered probes to `Suspect`/`Dead` peers never open loss
    gaps in the pool `LinkEstimator`; bounded `u64::BITS`-window per-peer relay reliability ranking
    (`Detector::on_indirect_ack_from`, `on_indirect_nack`, silent timeouts,
    `ExtendMessage::overloaded`) deprioritizing overloaded or failing relays; derived burst relay
    widening bounded by `OUTSTANDING`; zombie rejoin incarnation jump past observed `Dead(inc)`
    (`Membership::advance_incarnation_past`, `Detector::rejoin_past`).
  - Deterministic `twice()` VOPR suite: `crates/hyper-swim/tests/hardening_sim.rs`.
- **`hyper-liveness` (`src/{lib,pair,group}.rs`):**
  - `Liveness::observed_run` reports the peer's newest observed monotonic run.
  - Self-contained `CorroborationKind::{IndirectReachable, BusyProgress}` and
    `Liveness::note_corroboration` / `Liveness::corroboration` (zero `hyper-swim` dependency;
    `Change` and `Refusal` enums unchanged): opt-in hold bounded strictly by one measured suspicion
    margin (`point + α`) so asymmetric direct drops do not trigger spurious elections while truly
    silent peers still expire and unilateral `Change::DiskSlow` detection is never suppressed.
  - Opt-in per-group `GroupHealth` overlay (`src/group.rs`, §3 item 4 below).
  - Deterministic `twice()` VOPR suite: `crates/hyper-liveness/tests/hardening_sim.rs`.

## 3. Open, to be measured before it is fixed

Items 2, 6 and 7 and part of 3 are settled by the traces (§2.6) and implemented in L-1's estimator
and election law; the remaining items keep their numbers, and item 10 is what L-1 left to L-2.

- **1. Heartbeat cost.** `η` minimizing `U` ignores what heartbeats cost, and the configurator
  shows what that means: on a LAN-like link (0.2 ms mean delay, 0.1 ms deviation, 1 % loss,
  10 ms elections, a month's MTBF) the optimum interval is the timer floor itself, whatever the
  floor (`qos::tests`). On the measured links the optimum is again the floor, now the correlation
  time. At one heartbeat per peer per floor, a node with many peers spends its network on
  liveness. Placement bounds the peers per node, and the cost per heartbeat must be measured
  against the data path and enter `U` before the fleet step. Measured for the node-pair stream
  (§2.8): 0.7 to 1.0 µs of the crate's work a heartbeat sent or taken, configurations included, two plane messages a pair an
  interval, and, on an idle node, one liveness write and flush an interval shared by all its pairs.
  The flush makes the floor `E[flush] + G` the bootstrap interval, until the receiver's first
  configuration asks for its optimum: in the simulation, a few tens of milliseconds once one
  heartbeat holds the margin (§2.8), and the floor itself while the many-heartbeat margins were
  allowed, a flush every half millisecond. What a flush costs a device's other work is the
  measurement to make before `U` prices it.
- **3. The first variance, in part.** A link with no history underestimates `V(D)` by an order of
  magnitude until it has seen a stall (§2.6), and Theorem 7's bound with too small a variance is
  not a bound. Closed by L-1: a delay past everything the history has seen, which no variance
  estimate can know of, is counted at its distribution-free probability `1/(m + 1)` (§2.6; for the
  node-pair stream a lateness past every one in its window, beside Cantelli's factor, §2.2), and
  the estimator refuses to configure before `τ_int` is measured. Open: the
  sampling error of the variance within the range seen, which a heavy tail skews low. On synthetic
  traces of the recorded macOS shapes (`crates/hyper-timing/tests/replay.rs`), 40 seeds of 2, 10
  and 60 minutes each kept Theorem 7's bound with the unseen term and also without it, the term
  halving the first two minutes' mistakes (macOS 100 µs shape: 11 with it, 46 allowed, against 22
  without, 51 allowed; flush shape: 2 with it, 15 allowed, against 8 without, 37 allowed): the models do not show the residual error
  mattering, and they are models. The candidate stands, to be measured on real links: seed a new
  link's history from its node's other links, since the stalls measured here are the hosts', not
  the links'. The fleet's first link has nothing to seed from.
- **4. A group stalled on a live node. Overlay built in `hyper-liveness` (`src/group.rs`).**
  Node-pair detection stays `O(1)` in group count and does not suspect a live node for one wedged
  group. Opt-in `GroupHealth` (`GroupState::{Healthy, Wedged}`, `GroupId`, `GroupChange`,
  `GroupRefusal`) tracks bounded `(group, peer)` work waits (`note_pending`, `note_progress`,
  `clear_pending`, `poll`) and flags a group `Wedged` only once its wait passes both the peer's
  measured `PairReport::freshness` and the group's own RFC 6298 progress `FlushTail` while the
  peer stays `Trust::Trusted` and its node-pair heartbeat count continues advancing, with zero
  per-group heartbeats and zero hardcoded timers.
- **5. Kernel receive timestamps on Windows.** Confirmed against Microsoft's documentation
  (`docs/research/timing.md`, "Winsock timestamping"): `SIO_TIMESTAMPING` exists from build 20348,
  but its receive stamps are attached by a NIC miniport driver that reports timestamping
  capabilities, with system configuration, and on no loopback path or virtual NIC. hyper-tokio
  therefore stamps a Windows datagram when it is read (§2.8, `docs/transport.md` §4b): its read
  delay is counted as the sender's, in the delays the detector measures and so in its margin, and
  in the round trip of an echo of it (§2.8, "The echo": a receiver stopped with heartbeats in its
  socket gives its peers a round trip that holds the stop). Open: every measurement of §2.6 on
  Windows, that read delay among them.
- **8. Strict timers.** A finer `G` shortens detection and costs power; on a laptop on battery
  that trade is measured, not assumed. On Windows the request is `timeBeginPeriod`; on macOS a
  timer with no leeway (real-time or critical urgency, or a strict dispatch timer), without which
  `G` is half of every wait. Neither is measured yet, nor a Linux host with high-resolution
  timers.
- **9. Bare Linux.** Every Linux number here is from Docker Desktop's VM: 1 ms ticks, and a disk
  image that is a file on the Mac. A Linux host with its own disk is to be traced the same way.
- **10. A link younger than its evidence. Resolved; the core's half built in L-2, the detector's
  half in hyper-liveness (§2.8).** The election law has nothing to run on
  before a quorum's paths have answered (no ballot) or before the leader's link has configured its
  detector (a few dozen heartbeats at `T_c`, §2.6, item 3), and a link that stopped receiving never
  gathers its evidence. The cause is that a link's detector judges only from its own history. The
  resolution, with no startup timeout:
  - *The first election needs no detector.* A member that knows no leader campaigns after its draw
    (§2.9): a group opened on links with no history elects as followers that suspected together do.
    It needs only `W`, and the ballot needs one measured round trip on each path of a candidate's
    quorum. QUIC gives every path its first sample in the handshake, before any group message: an
    RTT sample is taken on each ACK that newly acknowledges an ack-eliciting packet (RFC 9002 §5.1),
    the handshake's CRYPTO frames are ack-eliciting, and the first sample sets `smoothed_rtt` and
    `rttvar` (§5.3); the node-pair stream's echo gives one with its first answered heartbeat
    (`Liveness::round_trip`, §2.8). Before a path has a sample no member campaigns, and none could
    hear its vote.
  - *A link that stopped before its evidence is judged by what its node measured.* The evidence
    about a link's delays is not only the link's: §2.6 measured that the stalls are the hosts', and
    hyper-swim already judges a pair with no verdict of its own by its member's pool (§2.7), item
    3's candidate. Until a link's own estimator configures, its trust is judged by the margin the
    node's evidence configures — the wider of its pool's measure and the widest behaviour its
    configured links measured, scaled to the link's window (the prediction errors' variance is
    `V(D)(1 + 1/n)` at a window of `n`) and widened by the link's own errors — against the link's
    own expected arrival, anchored at its first heartbeat, or, for a peer from which none has
    arrived, one interval past the moment the node first attached the pair: an upper bound on the
    link's behaviour wherever the pool's premise holds, and so on its `β` (§2.8, "Judged before its
    own evidence"). That suffices, by this argument: a group elects only with a live majority of
    its voters. For `n ≥ 3` a live majority holds at least two members, so every live voter that
    must detect its leader's crash has a live peer in the group, and the node-pair stream between
    them (L-3 runs one between every two nodes that share a group) gathers its node's evidence: it
    feeds the node's pool, and it configures its own detector — two prediction errors and an Allan
    level of seven windows at Madras and Sokal's `m ≥ 6τ_int`, at least 56 heartbeats, at `T_c` or
    more apart. From the first of the two, the dead link, unconfigured, is judged and suspected at
    its next freshness point. The live link's own configuration is the one to count on: once it
    configures it asks its best interval, seconds on a coarse timer, and the pool, fed at that rate,
    could take minutes more (found by the Windows E2E: 43–118 s to elect on macOS, up to 29 minutes
    on Windows, §2.9). Two voters cannot elect without both, one never suspects, and a node with no
    live link has no peer to elect with. A crash in a link's first heartbeats is so suspected
    within the later of its node's first evidence and the link's freshness point, both measured.
    That evidence is itself bounded by the interval the evidence needs (§2.8): a live link too
    correlated at its floor for a short level waits there for a longer one, and configures there.
    Held in hyper-liveness's simulation
    (`every_link_configures_or_suspects_a_crash_within_its_bound`,
    `a_peer_never_heard_from_is_suspected`,
    `a_peer_dead_before_its_links_have_evidence_is_suspected_once_a_sibling_has_its_own`), its real
    processes and hyper-durable's shell (`a_leader_killed_before_its_links_have_evidence_is_replaced`).
  - *A node whose links all fell silent before it had any evidence* gathers none more: no
    heartbeat feeds its pool and none configures a link, so it judged no peer it had heard (mantle's
    deaf leader, which led for ever). Once its pool starves, it judges by what its pool's latenesses
    show at the most correlation they can carry and by its own stream (§2.8, "Judged with no
    evidence of its own"), both held while it is deaf; a node any of whose links feeds it is
    unchanged. A node that never heard any peer is not covered (`docs/STATUS.md`).
  - *A restart is not a crash the detectors can miss.* The stream carries the sender's run, a
    count it raises at every start (§2.8), and a later run is an incarnation's end: told to the core (`restarted`), the node is
    trusted and leads nothing it led before. hyper-liveness reports it, `Change::Restarted`, and
    hyper-durable's owner takes it to the core (§2.8, §2.9), as the E2E's members do.
  What stays open is §2.7's for the pool, and so for the widest configured link: its mean is wrong
  for a pair far from the node's other peers until that pair configures (the young link's own
  errors widen the margin as they come, but a peer that dies first has shown few), and while a
  history is young the allowance is loose (item 3).

- **11. A link that changes. Measured: the history stays, the `β` rule goes.** Every estimate the
  configurator reads is over the link's whole history, which is what makes the doubling the right
  renewal (§2.8) and its configurations few, and what makes a link that changes slow to be
  followed: once `V` has a history of `n` heartbeats, a regime of `V' = rV` from heartbeat `n_c` on
  moves it to `(n_c V + (n − n_c)V')/n`, so the change counts fully only once the new regime is
  most of the history. The `β`-doubled rule stood for this case, with a factor no rule gave
  (`V̂`'s relative standard error is `√((κ − 1)τ_int/n)` for errors of kurtosis `κ`: at
  `n = 1,000` independent heartbeats a doubling of `V` is 1.7 standard errors for the kurtosis of
  the 1 ms macOS trace, 357, and 22 for Gaussian delays). Chen, Toueg and Aguilera re-estimate from
  the `n` most recent heartbeats and leave `n` open (`docs/research/timing.md`); the estimator's own
  Allan levels measure the horizon past which averaging stops helping; and the staleness rule, for
  an estimate over a sliding window of `n`, renews every `n/2`. That design was built with the
  per-arrival bound (§2.2) and measured on 2026-10-03: the latenesses over a window sliding at the
  stationarity horizon the link's levels show (the longest level within the least deviation's
  tolerance before a longer one rises past it; the whole history where none rises), kept in
  half-window blocks combined by Chan, Golub and LeVeque's formulas, renewed at each block's close,
  the `β` rule dropped. Against it, the history with the doubling, the `β` rule dropped too, both
  with the evidence interval held until the first configuration (§2.8). In the simulation, worlds
  that change once every pair has configured (a calm macOS host whose freezes then begin; Linux's
  one-way delays stepping tenfold), 16 seeds of four nodes, every node's MTBF held at an hour or a
  day by a seeded fleet history of a thousand failures (left to the run's own exposure, the MTBF
  grew with each run's length and the comparisons followed it), after the change
  (`docs/benchmarks.md`, "The detector model, at its causes"):

  | world, MTBF | estimate | suspicions of live peers / allowance | a pair's an hour | mean spacing | a killed peer noticed (median / 90th / most) | `U` realized |
  |---|---|---|---|---|---|---|
  | freezes begin, an hour | history | 111 / 1,285 | 1.92 | 0.90 s | 1.52 / 1.86 / 2.09 s | 4.5·10⁻⁴ |
  | | sliding window | 614 / 15,563 | 2.40 | 1.65 s | 2.92 / 5.81 / 22.6 s | 1.1·10⁻³ |
  | delays step, an hour | history | 10 / 1,185 | 0.32 | 0.43 s | 0.65 / 1.08 / 1.40 s | 2.1·10⁻⁴ |
  | | sliding window | 38 / 6,906 | 0.45 | 0.63 s | 1.02 / 1.86 / 2.83 s | 3.0·10⁻⁴ |
  | freezes begin, a day | history | 0 / 1,482 | 0 | 2.95 s | 4.55 / 7.14 / 8.16 s | 5.7·10⁻⁵ |
  | | sliding window | 365 / 24,611 | 0.16 | 6.58 s | 10.3 / 26.6 / 101 s | 1.6·10⁻⁴ |
  | delays step, a day | history | 16 / 1,481 | 0.06 | 1.42 s | 2.54 / 4.04 / 5.20 s | 3.0·10⁻⁵ |
  | | sliding window | 25 / 19,116 | 0.02 | 3.23 s | 5.15 / 9.41 / 45.9 s | 7.4·10⁻⁵ |

  "`U` realized" is the measured unavailability: the elections the mistakes caused
  (`T_E` times the suspicions a second) and those a crash costs (the mean time to notice it plus
  `T_E`, once an MTBF). The history did better on every row: fewer suspicions in all four, a crash
  noticed 1.6 to 2.3 times sooner at the median and 2 to 12 times at the most, and `U` 1.5 to 2.8
  times lower, its allowance 12 to 119 times its suspicions (one row had none) against the
  window's 25 to 765.
  The window's cause: its unseen share counts only the window's arrivals, `u ≥ 1/(m_w + 1)`, which
  floors `β` at every margin, and the configurator bought that floor down with longer intervals and
  wider margins. And its horizon is read on levels that keep the whole history at the interval, so
  once a change has shown in them the window never grows back while the link stays at its interval,
  however long the new regime holds. The history's promise just after a change is the looser
  argument (its old latenesses are not exchangeable with the new ones, so its unseen share
  understates a record's chance until the history has doubled past the change), but it kept its
  allowance on every row, and the doubling renews it as the new regime fills the history. So the
  estimate stays over the history, renewed at each doubling, and the `β` rule is gone. A change-point
  test on the latenesses (Page's CUSUM, Biometrika 41, 1954) would need a stated average run length,
  a picked number. hyper-swim's verdict, renewed once a window over estimates of the whole history,
  is as slow to follow a change.
- **12. A campaign on a wrong suspicion.** The election law's expected time to a leader takes the
  suspicion as right: the span minimizes it for a leader that is gone (§2.3). A campaign on a wrong
  suspicion costs what the law does not count: the member knows no leader from its pre-vote until
  its leader answers, so it forwards no proposal and casts no fast-track vote, and the delay that
  outlasts a short wrong suspicion runs no campaign at all. With the detector's mistakes measured
  (Theorem 7's rate and duration), the span could minimize the expected cost over both cases; how
  the measured mistake durations compare with the span decides whether it would move.
  `crates/hyper-raft/ORIGIN.md`, "A draw at every arming", has the first numbers, from schedules
  whose detectors are wrong one time in ten.
- **13. An announcement answered. Built (2026-10-25).** A stop's announcement was one datagram
  (§2.8, "A stop announced"): lost, its peer detected the stop as a silence, and a remaining voter
  that wrongly suspected its leader before then asked for votes (§2.9, "A voter's stop announced");
  and its sender could not tell that a peer took it. A peer that takes it now answers it once with
  its next heartbeat, which echoes it and is proven as any, the stopping node sends it again at the
  stream's interval until the answer comes, and an owner learns which peers took it
  (`Liveness::stop_taken`), so that it may hand over once each did.

## 4. Steps

- **L-1** in `hyper-timing`, sans-io, done. `qos.rs` holds the Theorem 7 bound, the configurator
  and the split-vote span, each checked against a brute-force search and the split probability
  against its order statistic's law, exactly (rationals, every group of two to seven voters); the
  configurator takes the measured floors (`Floors`: `G`, `E[flush] + G`,
  `T_c`) and searches both regimes, one heartbeat in the margin at the base floors and any margin at
  `η ≥ T_c`, keeping the better, and `detector_at` gives the best margin at the interval a link
  sends at now. `link.rs` holds the estimator the traces specified (§2.6): `LinkEstimator`, NFD-E's
  expected arrival over the window `min(n_G, n_A)` under the drift bound, the mean and the variance
  of the prediction errors, `p_L` by Jeffreys, the unseen-delay term, freshness and suspicion events,
  feeding the configurator when its estimates have renewed, refusing it without evidence;
  `folds.rs` the timer-lateness fold for `G`, the flush fold for the sender's floor and the
  exposure fold for the MTBF. `election.rs` holds the election law (§2.3): the ballot from the
  paths' means, the span `W` charged to the detector as `T_E`, the base from the configured
  detector's `η + α`, the delay drawn in time beside the period-counting timer, the priority over
  `PathRtt`'s median with its window from `T_c` (§2.6, item 7); every tail takes the measured `G`.
  `ELECTION_MARGIN`, `PATH_WINDOW` and `GRANULARITY_NS` are gone. Each is bounded and nothing
  allocates once built: a heartbeat costs 77–129 ns, and the law's operations are measured against
  the law before it, focal-timing and slates' (`docs/benchmarks.md`, "hyper-timing against
  focal-timing and slates' timing"); a replay of synthetic traces of the recorded shapes keeps
  Theorem 7's bound, and the trace analyser takes its window, loss and bound from the crate.
- **L-2** the core, done (§2.9): elections started by suspicion with the randomized delay of §2.3,
  check-quorum from the detectors, no per-group timers, idle groups silent, item 10 closed.
- **L-3** the transport, done (§2.8): `crates/hyper-liveness`, one heartbeat stream per node pair on
  the datagram plane, shared by every group the pair shares and silent for a pair that shares none;
  each heartbeat proving a durable flush made after the previous was due; stamped on receipt by the
  kernel through hyper-tokio's plane socket (`SO_TIMESTAMPNS` on Linux, `SO_TIMESTAMP_MONOTONIC` on
  macOS, read-time on Windows, item 5); each pair's NFD-E estimator configured from measured
  floors, by `qos::configure_arrivals` over its latenesses since 2026-10-03 (§2.2, §3 item 11),
  renewed as the window renews; each suspicion stating its bound from the echoed
  round trips. A heartbeat allocates nothing once configured and costs 0.7 to 1.0 µs of the crate's
  work; per node, the stream's cost does not grow with the groups (`docs/benchmarks.md`,
  "hyper-liveness"). Its follow-ups (§2.9) done: every link configures or is judged by its node's
  pool, its correlation measured online at its interval, a moved interval expected, a restart
  reported (`Change::Restarted`).
- **L-4** the E2E member and harness on L-1–L-3 (§2.5), done: hyper-durable-e2e's and
  hyper-raft-e2e's members run on their own detectors, and neither test computes a period, a tick, a
  tolerance bound or a count of elections (§2.9, "On real detectors").
- **L-5** mantle, focal and slates on it.
