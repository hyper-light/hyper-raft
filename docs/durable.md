# hyper-durable: the durable shell around the Raft core

> Status (2026-10-02): the shell's D-1 core is built (`crates/hyper-durable`, §15) on core steps
> R-4 (§2.1), R-5 (§5.1), R-6 (§4.4) and R-7 (§5.2).
> Sources and what each establishes are in
> `docs/research/durable.md` ("research §n"). This replaces `docs/raft.md` §4's plan to extract
> mantle's replica: the shell is designed from all three projects' shells and the literature, then
> built and measured against each of them (`CLAUDE.md` §1a).

The core (`crates/hyper-raft`) decides; it never writes, sends or applies. A shell turns what the
core asks for into durable log writes, messages, applied entries and answers, in the order Raft's
safety needs, and turns what the log and the network report back into calls on the core. Three
shells do this today, each answering the same question with a different medium and different
rules: mantle's `Replica` over its shared device log, focal's `DurableNode` over its shared WAL, and
slates' whole-state publication to its anchor's memory (research §6). `hyper-durable` is one shell
for all three, generic over the log and the state machine, whose release rules are stated as
invariants, not as modes.

## 1. The three shells, and what each gets wrong

| | mantle `Replica` (origin/dev `1275bf8`) | focal `DurableNode` (`7a6170e`) | slates publication (`ec5e0df`) |
|---|---|---|---|
| Medium | hyper-log `GroupLog`, one log per device, group commit, persist records, confirmation by a later record | focal-log shared WAL; each group commit is data, fence file and a rename's directory entry | `SavedRaft` re-encoded and BLAKE3-hashed into one of two anchor-memory slots |
| Readies out a group | one | one | none: the publication is synchronous |
| Inputs while a write is out | held: messages to a window of appends a member, ticks to `2·election_tick` | refused `PersistencePending`; the host queues | not applicable |
| Leader's appends | sent before its own write (thesis §10.2.1) | sent early since F17 (`sendable`) | after the publication |
| Commit | volatile; restart writes the engine's applied index into the log | volatile, rides the next record; written after a quiet period; logged before a configuration change or anything in a control group applies | in the publication |
| Repair | uncertainty mark from the persist record; votes judged against it; asks for a snapshot reaching it; damaged group rebuilt under a new identity | a log damaged before its fence does not open; member replaced | publication refused when its hash differs |
| Accounting | none | memory budget reserved before every transition; staging, retained log and output charged | proposal refused when the record's region would overflow |

Known defects and costs, each from the project's own record or from reading its code:

- **mantle.** An answered update waits for two flushes, its frame's and the record that confirms
  it, because one `Ready` is out at a time: a closed-loop append went from 4.33 to 8.65 ms
  (mantle `docs/measurements/2026-09-29-log-confirmation.md`). Proposals, reads and campaigns are
  refused `Stalled` while a `Ready` is out (replica.md §7). Held ticks replay a burst of timer
  firings after a stall; focal records that a member replaying them "campaigns for a leader that
  was only as slow as itself" (focal 27 §9). Reads wait for the round out before their own leaves,
  up to a round trip more each (focal 27 §10). Repair ships a whole snapshot where CTRL ships the
  lost entries (replica.md §7; research §5). A damaged frame that is not the last fails the whole
  log. Read against focal's F17 (research §4): committed configuration changes are applied on a
  volatile commit (`Replica::apply`, `changed`), and a replacement ends when every voter reports a
  commit (`configuration_known`) that is itself volatile. The first test of D-1 (§11) decides
  whether a kill inside that window leaves a group that cannot elect.
- **focal.** Every mutation is refused while a write is out, so each owner keeps an ingress queue of
  its own. The retained log is all in memory (`RamLog`). A group commit is three device flushes, an
  open item in focal 27 §9. Measured: one voter 12.8 ms an entry, three voters on one disk 36.2 ms
  median and 28,880 entries a second (research §4).
- **slates.** A transition costs the retained record's bytes, about 0.8 ns a byte, 70 µs at 1,000
  entries and 3.1 ms at 50,000 (research §6), bounded only because compaction keeps the record
  small; its durability is a daemon crash's, not a power loss's, by design of the anchor.

## 2. The pipeline

### 2.1 Readies ahead of their persistence (core step R-4)

Every defect of mantle's and focal's above has one cause: the core takes no call while a `Ready` is
out (`RawNode::operate`), so a shell must either hold what arrives (mantle) or refuse it (focal),
and a group's next write cannot start until its last is answered, which on hyper-log is two
flushes. etcd's and raft-rs's cores both lift that restriction (research §3): a core gives the next
`Ready` before the last is durable, keeps stepping messages and taking proposals meanwhile, and is
told, in order, which `Ready` became durable. CockroachDB measured 7–38 % lower average and 9–44 %
lower p99 latency from 1,000 to 32,000 writes a second, and etcd's rafttoy 29 % lower latency and
73 % more throughput at saturation (research §3). On hyper-log it also removes mantle's second
flush under load, since the next frame's persist record confirms the last.

hyper-durable is built on that core, which is a core change, **R-4**. It is in
(`crates/hyper-raft/src/node.rs`, `src/log.rs`); as built:

- **The calls.** `RawNode::ready` and `ready_in_place` may be taken while earlier `Ready`s' writes
  are out, up to `Limits::readies_in_flight` of them (one by default, the owner that finishes each
  write before it takes the next; the shell sets its store's depth, §6); one more is refused
  `Capacity` and changes nothing. A `Ready` taken is issued by `RawNode::advance_issued(ready)`:
  until then the member takes no operation, as before, and `RawNode::to_persist` reads what it
  gives. `RawNode::on_persist(number)` (and `on_persist_keeping(number, keep)`) says every `Ready`
  through `number` is durable, in the order issued, and returns what follows (a `LightReady`).
  `RawNode::in_flight` says how many are out. `advance_append` and `advance_append_keeping` are
  `advance_issued` and `on_persist` of the same number, so every existing caller and the raft-rs
  differential are unchanged.
- **The unstable log keeps its entries until they are durable** (etcd's rule, research §3), with
  a mark for how far writes were issued (`Unstable::issued`, and whether its snapshot's was); a
  `Ready` gives only what is past the mark, and a replacement below the mark moves it back. At a
  notice, what the write vouches for leaves (`Log::take_stable_to`, `Log::take_stable_snapshot`);
  `ready_in_place` and `on_persist_keeping` keep their zero-copy contract, the entries given up at
  the notice. An issued write remembers the last entry not yet durable when it was issued: every
  entry before it was given by it or an earlier one, so all are durable with it.
- **ABA, both guards.** etcd's: an issued write remembers the term it was issued in, and a notice
  heard in a later term makes no entry or snapshot durable. Liveness needs nothing more: every change of term
  is a write of its own (the hard state), whose notice vouches for every entry before it. Then
  raft-rs's: what a notice names leaves only where the unstable log still holds it past its offset
  (`Log::take_stable_to`), and the durable index moves only below the first index not durable and
  where storage holds the term (`Log::maybe_persist`). The directed test
  (`a_notice_heard_in_a_later_term_makes_nothing_durable`, etcd's five-step schedule) fails with the
  term guard taken out.
- **What leaves when** (I1, I2, I7; refined from the plan, which attached answers to the write that
  made them). Every message of a member that does not lead is a persisted message of the `Ready`
  that takes it, as before; that write holds, with every earlier one, all the member held when the
  messages were made. A leader's leave at once only while the term and vote it leads in are durable
  (new: etcd's rule that no message leaves before the latest hard state is durable; it is reached by
  a sole voter elected with learners, whose term rides the same `Ready`). What a notice makes (a
  leader's commit, the fast track's word that a member holds a proposal) leaves with the notice only
  when the member leads with a durable term and vote, or nothing is out or left unwritten; otherwise
  it waits in the queue for the next `Ready` and leaves as that one's messages do.
- **A leader counts itself toward a commit only at the notice** (I3; thesis §10.2.1, as before), and
  may commit earlier by a majority of followers. It need not have a durable log to be elected: a
  sole voter is elected while its writes are out (`Raft::become_leader` no longer refuses that).

**The gate as run.** The raft-rs differential unchanged at depth one (every campaign of
`tests/differential.rs`). At depth `k` raft-rs is no oracle: it moves entries to storage when a
write is issued and has no term guard, so at the schedules the guard is for it counts durable what
a write still out will overwrite, and the two cores disagree there by design. Depth `k` is held
instead to a durability oracle against each member's disk at every step (`tests/pipeline.rs`, §3
below), over schedules that interleave persistence steps (take and issue, a write durable, a notice)
with everything else, crashes at every persistence step of a schedule in turn, and the fast-track
schedules with readies persisted at random lags. The TLA+ model (`docs/models/README.md`) is
unchanged: its member acts atomically on durable state, and R-4 keeps every output behind the
durability it depends on (I1, I2, I7), so a run with writes out maps to a run of the model in which a
member's step happens when the write that carries it is durable, and a crash that loses writes out
is the model's crash. A pending write as a state of its own is not modelled; adding it recounts every
configuration's budget in CI.

### 2.2 One `drive`

The shell has one non-blocking entry point for work, `drive`, called by the owner when it stepped
something into a replica or when a write completion woke it. Each call does, in order:

1. **Take completions.** The log's answers for this group, in submission order. For each durable
   write: release its persisted messages; tell the core `on_persist(number)`; record the commit the
   write stated (§4), which the core reads from the `Ready`'s hard state itself, and is told with
   `commit_durable` for a write the shell made beyond it (§4.4). A failed write fences the replica (§2.4). Completions are taken only here, and
   a write submitted in this call is never polled in it: whether a flush happened to finish
   microseconds after submission must not decide what a call gives out (mantle's determinism
   finding, replica.md §5).
2. **Apply** what the core gives to apply and the commit fence allows (§4), answering each entry's
   callers: one page a drive at most, the core's committed page (`max_committed_size_per_ready`,
   entries counted as the core counts them) or one entry larger than it, whatever the writes
   answered in step 1 gave. What is committed past the page waits as entries behind the fence do,
   with the core's apply paused (§4.4), and for the next drive only: the drive says it is due
   (`Driven::more`). So what one drive hands the state machine is bounded as one `Ready` is (§7's
   quantum), and an owner reserves a page and an entry for it before the drive (focal's hand-over
   machine, focal 27 §15.7).
3. **Take a `Ready`**, if the core has one and the group has fewer than the log's depth of writes
   out (§6): give out at once the messages that answer for no write (a leader's appends and
   heartbeats, snapshots, confirmed reads); attach the rest to the write; lay out the write
   (snapshot point, entries, hard state, fast-track proposals, commit, §2.3) and submit it with the
   owner's waker; `advance_issued`.
4. Repeat 2–3 while the core has a `Ready` and depth allows, up to the owner's quantum (§7).

Nothing is held between calls but the writes out, each with what waits for it.

An owner that takes requests in batches drives each replica a request reached, whether or not its
step left the core anything ready. A step that gives no `Ready` still owes its frame an answer:
- an older-term message the core passes over;
- a heartbeat's answer at a follower;
- a refusal the core returns.

The poll that answers the frame is the drive. focal's owner learned this (focal `de6840c`). It
batched requests and drained at the batch's end only the replicas with `has_ready()`. A peer frame
whose step left nothing ready waited for its 750 ms deadline, and a test that pumped one frame at a
time stalled behind it with no leader. Every request a batch takes now owes the batch its drive.

The E2E harnesses' members learned it too (2026-10-15). Each reads its socket after a drive, for
what came while it drove, then waits until the replica's deadline or its stream's wake, and drives
after the wait. What that read took waited for the wait to end: a member with nothing timed, the
one voter of its group, held a read its core had answered for good, until another datagram came
(hyper-durable-e2e's `founder`, CI run 38523559088 and twice in a soak: "reads 1 waiting, 0
confirmed, 1 held by its core", no write out, no deadline). A member that took anything since it
drove, or handed its replica a word of its stream, now drives before it waits; each harness's
`taken-while-driving` holds its one member where a drive ends, sends it a read, and lets it go, and
the read is answered with nothing more sent (on the old loop it never was).

### 2.3 What one write holds, and in what order

One write is one log update: the snapshot's point, the entries, the fast-track proposals, then the
hard state and the commit. Written in parts when it exceeds a frame (`GroupLog::parts`), entries
first and hard state last (mantle replica.md §3), so a crash between parts leaves only entries no
one acknowledged; the write is durable once every part is, and each part counts against the
group's depth (§6). A snapshot's state is made durable by the
state machine before the write that moves the log's start to it (mantle's rule: the log never
starts past what the state machine holds), and an install the log never recorded is finished at
open. The snapshot a leader sends a member behind its log's start is the state machine's image,
at a point it applied, with the configuration the group held there (research §1, the Raft paper's
§7): a machine that keeps its owner's checkpoints, as focal's does, serves the latest, behind what
it applied, and the member applies the changes after it from the log.

### 2.4 Failures

A write refused for room another write frees (`Backlog`, `Full`, `TooManyGroups`, `Busy`) waits,
whole, with the writes after it untaken (hyper-log refuses each one sent behind it, `Behind`), and
the replica refuses calls `Stalled` until room may have been freed: its own compaction durable, or
its owner's word (`Replica::resume`); made again before, the writes would only be refused again, a
refusal a drive. They are made again as one write of everything the refused writes held, the
entries a `Ready` issued that are not yet durable (`Unstable::issued_entries`) and the fast track's
proposals among them (`RawNode::issued_proposals`: the core keeps those of every write issued until
its notice), whose notice is the last refused `Ready`'s: a member that cannot persist takes no part
(mantle, audit S04). An entry no write was issued for is not in it, nor a commit past the entries it
holds (I7): written there, under a notice that does not cover it, the entry would be issued again in
its own `Ready`, and the store, already holding it, would let a compaction pass it before that
write, which it then refuses below its start (the shell's simulation, seed 9785 of its fourth shape: a
leader applying ahead of its write applied what its followers took from that `Ready`, and compacted
while the `Ready`'s write stalled). A
snapshot the core took meanwhile, which no `Ready` gave, is not in it, nor the entries after it: the
state machine has not installed it, and the log would start past the state machine (I8); its own
`Ready` installs it and writes it, and the write made again states no commit past what earlier
writes hold. The messages a refused write held leave with the write made again only where the
core's log still holds the entry it ended at when that write was laid out (its tip; by Log
Matching every entry before it is the same): the core takes inputs until the refusal is taken,
and a later leader's append may cut back the entries a refused write's acknowledgements named, so
made again they would acknowledge what the write no longer holds (I2). Such messages are dropped,
as the network may drop any message (the shell's simulation, seed 3828 of its second shape, 2026-10-15:
an acknowledgement of 46 released over a log made durable to 41). A
snapshot report that arrives meanwhile is kept, the latest per member, since replication to that
member pauses until its fate is known (a mantle simulation seed found a lost report pausing it for
good).

A write the store holds for its owner (`Fault::Held`) waits the same way, whole. It is not a
refusal for room: the store refuses it until its owner meets a precondition of the store's own,
which the store names in its own type (`LogStore::Hold`, read through `Replica::held`). focal's
store holds the first entry that needs a successor decoder until the group's record of that floor
is durable (focal 27 §15.5, O2). The owner meets the precondition outside the log and gives the
store what it met (`Replica::release`), which resumes the replica. The owner may learn of a hold
from the store as the write is submitted and release it before the shell has taken the refusal:
the release is kept then, for the store holds nothing when the refusal is taken, and the writes
are made again at the next drive. The shell counts such writes (`Writes::held`). A store that holds a write refuses every write submitted behind it
(`Fault::Behind`), as hyper-log does behind a refusal, so no later write is durable before the
held one. Nothing that depends on the held write leaves before it is durable (I1, I2), for it is
one of the refused writes made again.

Any other failure fences the replica: a failed flush leaves the device's contents unknown
and the page cache marked clean (Rebello et al., research §5), so the shell drops every write out
with what waited for it, answers every call `Fenced`, and the node reopens the log and the member
from what is durable.

## 3. The invariants

Stated over a member's durable state `D` (what a restart would read) at the moment an output leaves.

- **I1 (promises).** A message that carries or depends on a term or vote leaves only once `D` holds
  that term and vote (thesis §3.8). A candidate's requests and every vote leave after their hard
  state is durable, and a candidate's request names only a last entry `D` holds, or one `D`'s log
  has passed: a request's write is followed by later ones before its notice (I7), and an append of
  the term's leader among them may cut the log the request was made from. Voters judge a request
  by the last entry it names (§3.6.1), so a `D` at least as up to date as the one named holds every
  entry a voter granting it could require (`docs/sim.md` §15.9).
- **I2 (acknowledgements).** A follower's acknowledgement of index `i` leaves only once `D` holds
  every entry through `i` with the terms the acknowledgement names. The fast track's "held" answer
  for a proposal leaves only once `D` holds the proposal (focal 27 §4.4).
- **I3 (self-count).** A leader counts itself toward the commit of `i` only once `D` holds `i`
  (thesis §10.2.1); it may commit `i` earlier by a majority of followers ("still safe", §10.2.1).
- **I4 (apply).** An entry is applied only once committed. It need not be in `D` (§4.2).
- **I5 (restart-acted state).** A change of configuration, and any entry its state machine says a
  member acts on at its next start, is applied only once `D` states a commit covering it (§4.1).
- **I6 (answers).** A client's answer leaves only once its entry is applied, which by I4 is after
  its commit: a commit is durable on a quorum whether or not this member's record of it is.
- **I7 (order).** Writes become durable in submission order, and a write's persisted messages leave
  after every earlier write's. A commit a write states names only entries that write or an earlier
  one holds.
- **I8 (start).** The log's start never passes what the state machine holds durably, and the state
  machine never opens past what the group committed without the log being told (§4.3).
- **I9 (a vote counted).** A candidate counts its vote for itself only once `D` holds it, as a voter's
  vote leaves only once that voter's `D` holds it (I1): a vote counted before, by a candidate that
  wins on it and crashes with it unwritten, is one it may cast again in the same term (etcd's core,
  `raft.go` `campaign`). A sole voter, which campaigns at once by suspicion, waits for that write
  with no campaign armed: campaigning again at a wake before it, it moved its term past the write
  each time, and an owner wakes a member after every call (hyper-durable-e2e's one member reached
  term 1,232,434 before one write outran the calls between them, 2026-10-15).

I1–I3 and I7 are etcd's and raft-rs's contracts (research §3); I5 is focal's F17 (research §4); I8 is
mantle's; I9 is etcd's (raft-rs counts the vote at once, which its synchronous `Ready` makes durable
before the next step).

Where each is kept, as of R-4:

| | Enforced | Tested |
|---|---|---|
| I1 | `RawNode::ready_given` (a leader's messages leave at once only with its term and vote durable; every other member's wait for the write); `RawNode::releases_now` for what a notice makes | `tests/support/lagged.rs`, `check_message` and `Lagged::take`, at every write's durability and every release; `a_sole_voter_leads_only_once_its_vote_is_durable` |
| I2 | the same, and the write that takes a message holds everything the member held when it was made | `check_message` (acknowledgements, the fast track's word); `a_followers_answer_waits_for_the_write_that_holds_what_it_says` |
| I3 | `Raft::on_persist_entries` moves a leader's own progress, reached only from a notice; `Raft::reset` starts it at what is durable | `Cluster::check_durable` (its own entry on its disk; each commit held durably by a majority of each half of its configuration); `readies_are_taken_while_writes_are_out` |
| I4 | `Log::next_entries_since` and `next_range_since` give only what is committed and durable here, or a leader's own committed entries where it applies before its write is durable (`Log::unpersisted_after`, §4.4) | `Lagged::apply`, every entry given to apply; `a_leader_applies_its_own_committed_entries_before_its_write_is_durable` |
| I5 | the shell's commit fence (§4.1), with the core's apply pause (`RawNode::pause_apply`) and durable commit (`RawNode::durable_commit`, `commit_durable`), R-6 | `Lagged::release`: the schedules' harness keeps the fence as a shell does, stating a commit only as `Ready`s give one, holding a change and every entry after it until its disk states a commit covering it, and paused meanwhile. Before R-6 it recorded the commit before every apply; without that, a 4,000-step schedule (seed 19, `random_interleavings_keep_every_invariant` at three writes out) reproduced §4.1's hole, a sole voter that restarted without its commit reverting to the configuration before changes it had applied, electing itself by it, and leaving a group that cannot elect. `an_owner_that_pauses_apply_is_given_nothing_more` |
| Answers (R-6) | `node::state_durable_commit`: an answer to an append or a heartbeat states no commit beyond what is durable when it leaves | `check_commit` at every release; `an_answer_a_notice_releases_states_the_durable_commit` (fails on R-4); `an_answer_states_no_commit_that_no_durable_write_stated` (mantle's case) |
| I6, I8 | the shell's (§4; D-1) | §15's table |
| I7 | `RawNode::on_persist` takes notices in issue order; a `Ready` gives only what no earlier one gave | `Lagged::make_durable`: once a write is durable the disk holds the term, vote and log the member held when it took the `Ready` |
| I9 | `Raft::on_vote_durable`, from `RawNode::on_persist` and `advance_append`: a candidate's vote for itself waits there for the write that holds it; a sole voter's campaign waits for it unarmed (`Raft::wake_follower`) | `a_sole_voter_leads_only_once_its_vote_is_durable`; `tests/suspicion.rs`: `a_sole_voter_waits_for_its_own_vote_and_campaigns_once`; the shell's simulation, Election Safety's oracle (seed 206 of its first shape had two leaders of term 3 before) |


Where the shell keeps each, as built (D-1, `crates/hyper-durable`; the oracle and its checks are
`tests/support/cluster.rs`, run by `tests/sim.rs`):

| | Enforced in the shell | Tested |
|---|---|---|
| I1 | a `Ready`'s persisted messages leave with its write's answer, answers taken in submission order (`Replica::take_answers`, `durable`); a write refused for room releases nothing until it is made again (`refused`, `make_again`); a marked member's refusal flagged lost is a persisted message of the core's like any other (R-5) | `check_promises` on every release, against the sender's disk; mutated to release a `Ready`'s persisted messages at once, the schedules fail ("MsgRequestVote of term 1 left with term 0 durable") |
| I2 | the same | `check_acknowledgement` on every release |
| I3 | the core's; the shell tells it a write is durable only from that write's answer | `check_leader_commit`: every commit new to the group, held by a majority of each half of the configuration that decided it, through steps in which the leader stepped down |
| I4 | the shell applies only what the core gives (`walk`), reading a leader's own entries past the store where the core holds them (`Config::apply_unpersisted`) | `check_applied`: every member applies the same entry at an index; `a_leader_applies_its_own_term_before_its_write_is_durable` |
| I5 | `Replica::walk` stops at a change or an entry `StateMachine::acts_at_start` past `C_d`, holds the page (`behind_fence`) and pauses the core (`pause_apply`); `Ready`s go on and state the commit, or a write of the commit alone does (`commit_write`); `release_fence` applies once `C_d` covers it | `check_applied` at every drive; `Cluster::restart`: every entry acted on before a crash is applied again from the member's own durable state before it hears from anyone; `tests/directed.rs`, the four cases of mantle `1c179e8` and focal's two F17 cases with the power cut at every device operation in turn, all of which fail with the fence taken out |
| I6 | answers are what `StateMachine::apply` returns as it applies; reads leave once applied through their index (`release_reads`) | `reads_past_the_bound_are_refused`; the schedules' reads |
| I7 | every write states the core's commit, or the last entry where the member decides alone; a write of the commit alone states no more than the entries written (`written_through`); a commit stated past what the log holds once the write is durable fences (`durable`); hyper-log refuses writes sent behind a refused one (`LogError::Behind`) | `Cluster::durable`: once a write is durable its disk's commit is an entry it holds; a 600-seed soak found a commit-only write stating entries not yet written, fixed by `written_through` |
| I8 | `install` before the write that moves the start; a compaction never passes the state machine's durable index, what the log holds, nor a start still out (`compact`); `repair_at_open` | `check_start` after every step; `an_install_the_log_never_recorded_is_finished_at_open`, `a_state_machine_past_the_logs_commit_raises_it`, `a_state_machine_past_the_logs_last_entry_moves_its_start`, `a_log_that_starts_past_the_state_machine_does_not_open` |

## 4. The commit fence

### 4.1 Apply only on a commit the log holds, where a restart acts on it

A member's commit is volatile (thesis §3.8) and is re-learned from its group after a restart. In a
core whose configuration takes effect when applied (etcd's, and hyper-raft's before
`docs/raft.md` §3.4), the configuration reverts with it, and a member that restarted without the commit counts the members the change
removed: two voters of which one was removed and stopped leave one that cannot elect itself
(focal's `cli_network`; etcd's doc states the same hole for two-member removal, research §3). And a
member that acts on applied state at its next start, before its group tells it anything, acts on
state that ran ahead of what it will reopen with (focal's `cli_upgrade`).

The shell keeps `C_d`, the durable commit: the greatest of the commit the last durable write stated
and the index the state machine reports durable (`StateMachine::durable`). Then:

- An ordinary entry is applied on the core's commit.
- A change of configuration, and an entry the state machine marks as acted on at start
  (`StateMachine::acts_at_start`; a whole group says so for every entry, as focal's control groups
  do), is applied only once `C_d` covers it. Until then the shell holds that `Ready`'s committed
  page and asks the core for no more (core step R-6, `RawNode::pause_apply`, an apply pause like
  etcd's `applyingEntsPaused`), and makes sure a write states the commit: the next `Ready`'s write
  carries it, or, when none is due, a write of the hard state alone, which the shell then tells the
  core (`RawNode::commit_durable`). Configuration changes are rare: the
  cost is one flush each (focal 27 §9).
- A member campaigns only once it has applied every change it has committed (the core's rule), so a
  member holding a committed change behind the fence does not campaign by the configuration before
  it.

For a fenced entry `C_d` is always the logged commit: the state machine cannot be durable past an
entry it has not applied. And the logged commit names only entries the same or an earlier write
holds (I7), so a fenced entry waits for its own durability too, which §4.2 never skips.

Otherwise the commit costs no write of its own (focal F17): every write states the latest commit
the entries it or an earlier write holds allow, and a `Ready` whose commit moved alone, which need
not sync (`Ready::must_sync`, etcd's `MustSync`), makes no write: the shell tells the core
(`RawNode::defer_commit`), which then vouches for no commit from it, takes back the release given
with it, holds its answers to the durable commit (the shell defers before it takes the `Ready`'s
messages, and the core refuses a deferral after), and gives the commit again by the next `Ready`'s
hard state or as the notice's `commit_index`, which the shell states in its next write that holds
anything and says durable by `RawNode::commit_durable`. The cost, measured: a follower's commit
moved alone is durable at its quiet write, a whole quiet period on, and its answers state no more
until then, so a leader that elects by suspicion stays active (`Raft::active`: a follower's stated
commit behind the leader's) and `configuration_known` turns true about one quiet period and a
heartbeat later after each burst. In the liveness world (`tests/liveness.rs`, a 50 ms quiet
period, 32 seeds), after a burst of eight entries the group sent 84.3 Raft messages and its last
53.5 ms after the burst applied everywhere, against 9.2 and 2.2 ms when every commit was written;
a group committing entries one at a time writes half as often (focal's commits bench). An owner
trades the two through its quiet period; a member that alone decides (it leads, it is the one
voter of a configuration that is not joint, the entries are of its term) states `commit = last` in
the very write that holds the entries, which is true exactly when that write is durable, and the
core's commit is checked against it after; and a commit no write has carried while the applied index
ran past `C_d` for a whole owner period is written then, one such write out at a time, waited for by
no one, so a member that stops reopens with what it applied. The period's end is the replica's
deadline (`Replica::deadline`, `Driven::wake`) while its log has room, so an owner that drives a
replica only at its deadlines, its log's answers and its messages writes the commit on time; before,
a group that went quiet with every member's applied index past its `C_d` and no timer of the core's
was driven by nothing again (found by `benches/quiet.rs`, §14 item 3). Here `C_d`'s state-machine part is what
saves the write: mantle's engine, durable on its own schedule, covers what it applied, and the quiet
write is due only when the engine has not persisted for a whole period; focal's state machine is the
log, and the rule is exactly focal's.

### 4.2 Apply before local durability, on a leader in its own term

A committed entry is durable on a quorum; waiting for this member's copy adds nothing to its
durability (TiKV RFC 0112; DeWitt et al.'s pre-commit, research §2–§3). The core gives a leader the
entries of its own term to apply once committed, whether or not its own write is durable yet
(R-6, raft-rs's `max_apply_unpersisted_log_limit` with the bound that is already there: such
entries are the core's unstable entries, bounded by `Limits`). A leader whose own disk is the
slowest of its quorum then answers at the quorum's pace instead of its own.

Kept from TiKV's conditions, with their reasons: only a leader, since a follower's apply serves no
answer; only entries of its term, which its own appends made, so no write in flight from another
leader can replace them (the ABA case of §2.1 is about entries a member took from others); never a
restart-acted entry (§4.1 needs it logged), and never compaction past the log's own durable index.
A member that restarts with its state machine past its log is the case TiKV argues safe: it
acknowledged nothing it had not made durable (I2), so it was not counted in the quorum that
committed what it applied, and its shorter log cannot elect it; §4.3 opens it.

**A leader whose disk stalls** (kiln's CP-T2.2). Where the group's nodes judge each peer's process
apart from its disk (`hyper_liveness::Liveness::set_disk_apart`, `docs/timing.md` §2.8), a leader
whose own disk stalls keeps its lead, its appends leaving with no write of its own (`take_light`),
its followers' durable answers committing, and applies and answers on their disks with this
section's rule. The group states the mode once (`Settings::disk`, `Disk::Apart`): open takes the
core's `apply_unpersisted` and the law of the leader's patience from it, and the owner sets the
node's liveness stream to it (`Replica::disk`), so its members never differ in it, and a member of
the other mode is refused by its heartbeats, typed (`hyper_liveness::Refusal::OtherMode`).

**The patience is a law** (Focal's condition 5; `src/patience.rs`). A stalled disk costs the group
nothing until the backlog it doesn't hold fills the room the leader's budget has left and its
proposals are refused, and a hand-over restores no commit the stalled disk blocks, every majority
needing that disk. So a leader hands the lead on once its backlog would fill its room within a
hand-over, and no time is stated. Each part is measured:

- the room: the budget's own allowance (`Budget::room`, the group's, never a room other groups'
  replicas share; `None` for a budget that refuses nothing, whose patience never ends for memory),
  and the entries the core takes not yet durable before it refuses one (`Limits::unstable_entries`);
- the entries the backlog takes before a proposal is refused, reckoned as the core holds them: each
  its payload, at the mean of those it holds, and its slot, the core's `Vec` of slots doubling when
  full and charged at once (`patience::entries_to_fill`). Reserving the next doubling's room at all
  times instead handed the lead on a doubling early, half the patience gone;
- the backlog's growth, entries a second at the tail of its rate: RFC 6298's bound,
  `smoothed + 4 · deviation`, over the rate measured over each wait on the disk a completion ended,
  or the rate of the wait under way where it is faster, so that a burst counts as it comes;
- the hand-over's time, from the leader's order to the first commit of a later term it sees, at the
  same bound over the hand-overs it ordered (`Replica::hand_over_time`); before any, the election
  its timing law expects and that election's round (`hyper_raft::Timing`).

Zero growth fills nothing and sets no deadline, and every product and quotient is checked. The
patience ends a hand-over's time before the room would fill at the growth (`Replica::disk_fill`),
and not before a hand-over's time has passed after both the leader's oldest write out and a voter
there to take the lead: a disk that answers sooner than a hand-over could begins none, and neither
does an heir come a moment before the leader's own disk answers (Focal's condition 6). At its end
the leader hands the lead to the voter that holds most of its log, of those its detectors trust
whose disks they don't judge slow (`Replica::disk_slow`, from each peer's own heartbeats,
`hyper_liveness::Change::DiskSlow`; kept for the members the configuration names, let go as one
leaves it), with `TimeoutNow`, which leaves without a write of its own, and orders again a hand-over
the core gives up (`Replica::handed_over` counts them). With no such voter it names none
(`Replica::heirless` counts the drives): an heir whose disk is slow could neither keep the lead's
writes nor win its campaign, whose vote waits on its disk. Nothing doubles: a second hand-over needs
the new leader's own backlog to fill its room, its disk not slow when it was named, so a group hands
over at most once a fill time, less a hand-over, however its disks stall in turn.

**A full budget still drains.** Its room gone, a replica refuses each input it would have to hold
(focal's R28, §6), and three things it held kept it full for good once a stall had filled it, the
liveness harness found, so each is undone. A reservation the budget refuses is asked again once the
core has given back the room it holds spare (`Raft::trim`): a backlog's slots and a burst's message
queues stay with the member once they drain, kept for the next one (core step R-4), and a member
whose disk let go held them, empty, past its budget, refusing the entries it lacked. An answer to
what the member asked (an append's, a heartbeat's, a vote's), which brings the core nothing it keeps
and is answered with nothing, is taken whatever the room (`Replica::step`): a leader whose stalled
disk had filled its room heard no acknowledgement again, and held its lead and its room though an
heir had come. A request is reserved for as before: its answer waits behind the writes out, and
taken with no room under a held disk, the answers piled up past the budget (777 KB of a member's
128 KiB).

**What it measured** (the liveness harness, `tests/liveness.rs`, a publish a millisecond):

- a 2 s stall of the leader's disk at a budget of 64 MiB, which the load fills in minutes, started
  no election over 10,000 seeds, every publish offered in it answered, the slowest in 5.2 ms, and
  none off a majority's disks (`judged_apart_ten_thousand_stalls_of_the_leaders_disk_start_no_election`);
- at a budget the load fills in about a second (128 KiB), a leader whose disk stops hands over before
  any proposal is refused for room: its fill read at the stop 0.87 to 1.0 s, its order 1,006 to
  1,009 ms in, no proposal refused in the run (8 seeds,
  `judged_apart_a_leaders_disk_that_stops_hands_over_before_its_room_fills`);
- each leader's disk stalled as it took the lead, for 60 s at 1 MiB: 7 hand-overs a seed, about
  8.1 s apart, none sooner than the fill less a hand-over the new leader read as it took the lead, no
  proposal refused for room, every publish applied, none answered off a majority's disks, at most
  two terms a hand-over (8 seeds, `judged_apart_disks_stalling_in_turn_hand_over_at_most_once_a_fill_time`);
- every member's disk held a second past the leader's patience (the law's, its room filling) spent
  no term and began no hand-over in each shape of condition 6 (let go together, 1 and 3 ms apart the
  leader's first or last, 150 and 300 ms apart the leader's first; a publish a millisecond, or one
  every 100 ms at 24 KiB), answered nothing off a majority's disks, and answered every publish
  offered in the stall after (8 seeds each).

**Switching the mode** (Focal's condition 1). The mode is the group's founding setting, each
member's owner stating it from the group's one definition, as fates are stated (`Settings::disk`).
A running group switches by a rolling restart, each member restarted in turn with the new setting.
As in any rolling restart, its leader goes last, once the others run the new setting, so the group
changes its leader once.

The build goes first. A build that doesn't know the mode's heartbeat bits (2 and 3) refuses a
heartbeat that sets them as malformed (`Refusal::Malformed`), as a build without Mantle's stopping
bit refuses a stopping heartbeat (`a_flag_past_the_known_bits_is_malformed`). A member switched
among such peers would be heard by none of them: suspected by each, and replaced were it to lead.
Today's mode sets neither bit, so a member on a build that knows them is heard as before. The switch
so takes two rolling restarts: every member onto a build that reads the bits, in the mode it had,
and only then the mode.

While its members' modes differ:

- **Safety holds.** Raft's safety rests on no liveness verdict, and each leader's commit rule is its
  own. A leader in the disk mode answers what a majority's disks hold (condition 2's model,
  hyper-check `tests/unpersisted.rs`); one in today's mode answers what its own disk and a
  majority's hold.
- **A mismatch is seen.** Heartbeats across the modes are refused for their disks
  (`hyper_liveness::Refusal::OtherMode`) and counted (`PairReport::other_mode`). The owner is told
  once as a peer's mode turns other and once as it agrees again (`Change::ModeDiffers`,
  `Change::ModeAgrees`;
  `a_heartbeat_of_the_other_mode_is_refused_for_its_disk_and_its_sender_judged_by_its_arrivals`).
- **No disk is misread, and the dead are replaced.** Each node judges a peer of the other mode
  apart from its disk, by its heartbeats' arrivals and round trips alone, from its own measure of
  them where it is alone in its mode; it reads neither their flush proof nor their disk verdict. A
  live process in the disk mode is never suspected for its disk; one in today's mode sends a
  heartbeat only once a flush proves it, so it may be suspected for that silence by either mode's
  judge (the next item). A dead process of either mode is suspected, and a group whose leader it
  was elects another
  (`a_dead_leader_in_a_group_of_two_disk_modes_is_replaced`: the leader alone in the disk mode, or a
  follower alone in it, 8 seeds each, a new leader within the same seed's failover in one mode and
  the detection deadline its judges report for the dead leader: a peer judged by its arrivals alone
  is suspected within that deadline, and the election after it is the law's, as in one mode).
- **A stalled disk in today's mode is still suspected.** A member in today's mode whose disk stalls
  sends no heartbeat until a flush proves one, so it is suspected for its silence, as today's mode
  suspects a stalled disk. Restart members onto healthy disks.
- **The patience applies only on a leader in the disk mode.**

### 4.3 What a member opens with

At open, from the log's view and the state machine's durable point `(index, term)`:

1. A snapshot the state machine installed and the log never recorded: the log starts there, holds
   nothing past it, and records it committed (mantle's `complete_install`).
2. The state machine past the log's commit and within its entries: the log's commit is raised to
   the state machine's index (mantle's `commit_applied`).
3. The state machine past the log's last entry (§4.2, or a lost last frame): the log starts at the
   state machine's point, as after an install. The state machine reports the term of its durable
   index, so this needs no inference from terms along the log; mantle inferred it and rebuilt the
   member where it could not (`ReplicaError::Damaged`), and `StateMachine::durable` returning the
   term removes that case.
4. The core is opened at the state machine's applied index and configuration.

### 4.4 As built (core step R-6)

In `crates/hyper-raft` (`src/node.rs`, `src/raft.rs`, `src/log.rs`):

- **The durable commit.** `RawNode::durable_commit` is the logged part of `C_d` as the core knows
  it: the commit storage stated when the member opened; then, at each notice, the commit each
  durable `Ready`'s hard state stated (the issue mark keeps it; it is durable whatever the term the
  notice is heard in, for it names only entries that write or an earlier one holds and a committed
  entry is never replaced, so etcd's term guard does not apply to it); and any commit the shell
  made durable by a write of its own, which it says with `RawNode::commit_durable(commit)`: the
  commit a `LightReady` gave (raft-rs's owners write it with the next record, mantle's never), the
  fence's write of the hard state alone, `commit = last` in the write of a member that alone
  decides, or the state machine's durable index folded in. It never goes back, and a commit beyond
  the log is refused, fatally. The core rests on one rule of the shell's, which was already the
  contract: a `Ready`'s hard state is written as given, its commit with it, unless the shell defers
  it (`RawNode::defer_commit`, §4.1) before it takes the `Ready`'s messages, and then the write
  vouches for no commit and its answers are held to `C_d`.
- **Answers carry it.** `MsgAppendResponse` and `MsgHeartbeatResponse` are made with the commit
  the member knows, as raft-rs's are, and held to the durable commit when they may leave: a
  `Ready`'s persisted messages at that `Ready`, to `C_d` or the commit its own hard state states,
  whichever is greater, for they leave once that write is durable; what a notice releases from a
  member that does not lead, to `C_d` then. A leader's messages are not walked: an answer that
  states a commit is made only by a member that follows, a member leads only in a later term, and
  it sends at once only once the write of that term is durable, which took every answer it made
  before. An answer states the lesser of the commit it was made with and the commit durable when
  it leaves, never a commit no durable write stated. Where the durable commit covers the member's
  commit nothing is walked at all, which is every `Ready` of an owner that writes every commit it
  is given. Where the rule it
  replaces said one:
  - a heartbeat moves a follower's commit while its write is out, and that write's notice
    releases the answer at once, nothing being left to write; no `Ready` states that commit, for
    the notice reports it as `LightReady::commit_index` and folds it into the hard state the next
    `Ready` is compared against. `an_answer_a_notice_releases_states_the_durable_commit` fails on
    R-4 (it says 3 with 2 durable), and the schedules' oracle fails at once with the old rule in
    ("member 1: MsgAppendResponse said commit 1 with 0 durable");
  - a shell's own answers, such as mantle's lost-entries report, state `C_d` likewise.
  mantle's case (`1c179e8`): a member commits as leader at a notice its owner never writes, and
  steps down in the same term by check-quorum. It answers nothing in that term, no other member
  leading it; its next answer is to a later term, and leaves with that term's write, whose hard
  state names the commit. So the answer states the commit only as that write makes it durable,
  and the core does not take the volatile commit for durable meanwhile
  (`an_answer_states_no_commit_that_no_durable_write_stated`). A leader's own
  `Progress::committed_index` stays its commit, as raft-rs's; its durable one is
  `RawNode::durable_commit`.

  **Against raft-rs.** raft-rs states the commit it knows. The two say the same wherever the owner
  writes every commit it is given, as the differential's owners do (each `Ready`'s hard state and
  each `LightReady` commit, told with `commit_durable`), so the differential compares unchanged at
  every setting and `tests/support/convert.rs` translates nothing. They differ only where an owner
  leaves a `LightReady` commit unwritten or hears notices behind its writes (depth above one),
  which the differential never runs; `tests/pipeline.rs` holds this core there.
- **The apply pause.** `RawNode::pause_apply`, `resume_apply` and `apply_paused`. While paused, no
  `Ready` or notice gives committed entries (nor a range), `has_ready` does not count them, and
  everything else goes on; `advance_apply_to` reports what the shell applied of the page it holds,
  and a snapshot given meanwhile replaces that page. etcd pauses by the bytes given and not yet
  acknowledged (`maxApplyingEntsSize`, research §3); here the shell pauses, since only it knows
  its fence holds a page. With it the fence holds at most one `Ready`'s committed page (§6).
- **Apply before local durability (§4.2).** `Config::apply_unpersisted`, off by default as
  raft-rs's `max_apply_unpersisted_log_limit` is zero. A leader that has it notes the last index
  before its term's entries (`Log::unpersisted_after`); once everything through it is durable here
  the apply bound is the commit, not the lesser of the commit and what is durable. It is cleared at
  every change of role (raft-rs PR #561). Given in place, a range's tail past storage is read where
  the log holds it (`Log::next_range_since` over `Log::any_entry`). The shell's part: a
  restart-acted entry still waits for `C_d`, which cannot cover an entry not durable here (I7); and
  no compaction passes what the disk states committed (the schedules' harness compacts only what
  its disk's commit covers, stating it first).

**The gate as run** is `docs/raft.md` §3's R-6 row; counts in `crates/hyper-raft/ORIGIN.md` and
`docs/benchmarks.md`, "The durable commit and the apply pause (R-6)".

## 5. Repair

The log tells crashes from damage (persist records and confirmation, hyper-log; PAR's CLSTORE,
research §5) and reports each group's health: whole; **marked** (a lost last frame whose persist
record survived: the term and vote are restored and the last acknowledged `(index, term)` is known);
**damaged** (a promise is lost: a vote or a fast-track approval no peer can restore). What each
calls for:

- **Damaged: rebuild under a new identity.** A member that lost what it promised "cannot safely
  rejoin the cluster with its prior identity" (thesis §3.8); PAR keeps two copies of the metainfo for
  the same reason. The node retires the identity, removes the group's records and joins a new member
  that a membership change swaps for the old one (mantle's `rebuild` and `membership::Replacement`).
- **Marked, as follower.** It judges a vote request against its mark, not its shorter log, refuses
  a transfer and suppresses its own campaigns, as mantle does: a candidate behind the mark could lack
  an entry this member helped commit. Once a leader shows it counts entries the member lost (a
  commit past the member's log), the member reports what it lost: an append refusal flagged `lost`,
  naming its durable last entry. The leader takes it as a regression of that member's progress, its
  match falling to what the member holds, and resends from there (core step **R-5**). This is CTRL's
  follower repair (research §5, §3.4): the lost entries, not a snapshot (PAR measured 1.2 ms and
  7 KB against 1.24 s and 32 MB). Lowering a member's match revokes no commit (commit is monotone and
  the entries are held by the leader); a forged flag only costs resends from an authenticated peer.
  A snapshot is sent only where the leader no longer holds the entries.
- **Marked, and its log is the most up to date** (PAR Figure 4(b), where mantle's rule elects no
  one). CTRL lets such a member lead and recover its own lost entries before it serves: for each
  lost `⟨term, index⟩` it asks the voters, fixes it from any `have`, discards it and everything
  after on a majority's `dontHave`, and waits on `haveFaulty` (§3.4.2–3.4.3). This is core step
  **R-7** (§5.2): with the suffix marks hyper-log keeps, the vote itself is the question, and a
  marked member is elected on its log, without its own vote, by a quorum of the others that answer
  for no more than it holds.
- **A damaged frame with later frames after it.** PAR identifies faulty entries by identifiers
  stored apart from them; hyper-log should report each group the frame touched as marked through
  the frame's range rather than refuse to open the log (a hyper-log change, open in mantle replica.md
  §7). The shell's rules above then repair each group in place.

### 5.1 As built (core step R-5)

In `crates/hyper-raft` (`src/raft.rs`, `src/progress.rs`, `src/node.rs`, `src/proto.rs`,
`src/wire.rs`):

- **The core keeps the mark.** `Config::lost: Option<Lost>` is what storage found when the member
  opened (`Lost { index, term }`: hyper-log's uncertainty mark, entries through `index`, of terms up
  to `term`, that the log may lack of what it acknowledged); `Raft::lost` reads it. It ends by
  hyper-log's own rule (`Lost::resolved_by`, mantle `docs/design/raft-log.md` §6) read from storage
  at open and at every notice (`Raft::settle_lost`): the durable log reaches the mark's index, or
  holds an entry of a later term from a leader, whose log holds every entry committed in the
  mark's terms before that one (Leader Completeness; terms never fall along a log). mantle's rules
  for a marked member (§5) move from the shell into the core: it judges a vote request against
  its claim, the mark (`Raft::claim`, in `step_vote`, for the vote and for priority's precedence), refuses
  to campaign (`Error::Lost`, and its deadline is none), forgets the leader whose silence asked it
  to (so it holds no lease on one that is gone), and refuses no one for priority (a voter that
  refuses for priority must be one the group could elect instead; a schedule of seed 560 found a
  marked member of the highest priority refusing every candidate as long as it was marked). The
  mark costs an unmarked member a test of an `Option` at each notice and each heartbeat, and nothing on an
  acknowledgement: the flag is read only on a refusal, and priority is judged where votes are.
- **The follower's word.** While marked, a member that is sent a heartbeat whose commit passes its
  log, or an append after a point past its log, answers with a refusal flagged lost
  (`Message::lost`, the format's flag bit 2, `docs/raft.md` §3.1), naming the last entry it holds
  (`reject_hint`, `log_term`) and its commit (held to the durable commit as every answer is, R-6).
  It is an ordinary refusal besides, so a leader that counts none of the lost entries probes as it
  always did.
- **The leader's repair** (`Raft::take_lost`, `Progress::lost`). A leader whose progress for the
  member is past the named entry takes it back there: `matched` falls to it, the member is probed
  from the entry after, its window and any snapshot under way are dropped, and its stated commit is
  the one the refusal names. The named entry must be the leader's own where the leader still holds
  it (what the member holds is a prefix of what it acknowledged, which was this leader's log, and a
  leader never cuts its own); a mismatch is a violation, dropped. It then sends from there: the lost
  entries, paged as any append; a snapshot only where it compacted them. Lowering `matched` revokes
  no commit (the commit never goes back, and the entries are the leader's), so a false word costs
  resends from an authenticated peer and nothing else (§5). Without the flag the refusal is one for
  an index the leader counts as held, which it takes for a stale answer
  (`Progress::maybe_decrease_to`): the group reaches a fixed point where the member never holds the
  entries again (`without_the_flag_a_leader_never_sends_the_lost_entries_again`).
- **The shell** (`crates/hyper-durable`, `Replica`) passes the store's health into `Config::lost` at
  open and keeps nothing of the mark: `Replica::mark` reads the core's. Its own rules (`judged_by_mark`,
  `refresh_mark`, the campaign filter in `emit`, the snapshot request `ask_repair` and its leader's
  `serve_requests`) are gone; `Replica::campaign` maps the core's `Error::Lost` to `ReplicaError::Marked`.

**The gate as run** is `docs/raft.md` §3's R-5 row; counts in `crates/hyper-raft/ORIGIN.md` and
`crates/hyper-durable/ORIGIN.md`, cost in `docs/benchmarks.md`, "Repair by entries (R-5)".

### 5.2 As built (core step R-7): a marked member's election

**The rule.** For a member `u` let `ω_u` be the `(term, index)` of the last entry of its durable log,
`μ_u` its mark while it is marked, and `κ_u` its claim: `μ_u` while marked, else `ω_u` (`Raft::claim`;
a mark not yet ended is always past `ω_u`). Pairs are ordered as Raft orders logs, by term and then
index (thesis §3.6.1). Then:

- a voter `u` grants a candidate `C` only if `ω_C ≥ κ_u` (R-5's judgment, kept);
- a marked `C` campaigns on its log: its requests name `ω_C`, never its mark, and its own vote,
  though cast and durable as every vote is, is not counted toward its quorum (`Raft::campaign`
  polls itself as a refusal); it campaigns only where the others can be a quorum of each half of its
  configuration (`Raft::may_campaign`; a sole voter and one of two wait, refused `Error::Lost`), and
  not in a fast group;
- elected, its mark ends (`Raft::become_leader`).

So a marked candidate is elected exactly when a quorum of each half of its configuration, without
it, answers for no more than its log holds.

**Why it is safe.** Two assumptions about marks, which are the store's:

- (M1) a member that durably acknowledged an entry `w` holds `w` in its log, or holds a later entry
  of `w`'s term or an entry of a later term (it took a leader's log past `w`, or compacted it into
  a snapshot past it), or is marked with `μ ≥ w`. hyper-log keeps this: a persist record stored
  apart from its frame survives the frame's loss and names the frame's last index and term, and two
  marks merge to the greater index and term (`docs/research/durable.md` §5, PAR §3.3.3–§3.3.4); a
  frame lost before its persist record was written was never acknowledged.
- (M2) the term and vote are never lost. A member that loses them is damaged and rebuilt under a
  new identity (§5); PAR keeps two copies of its metainfo for the same reason (§3.3.1).

Under (M1), `κ_u ≥ w` from the moment `u` acknowledges `w`, for good. Let `e` be committed in term
`T` at index `i`: the leader of `T` counted a quorum `Q` of its configuration holding an entry `w =
(T, j)` with `j ≥ i` (Raft commits only entries of its term, earlier ones by implication). Let `C`
be elected in a term `U > T` by grants `G`, a quorum of each half of its configuration, `C ∈ G` only
if `C` is unmarked. The quorums of the configurations a change passes through meet as Raft's do
(thesis §4.1 for a change by one voter, §4.3 for the joint configuration): the rule changes which
members' judgment counts, not the quorums' shapes, so there is `u ∈ G ∩ Q`. If `u = C`, `C` is
unmarked and its own log holds `w`. Otherwise `u` granted, so `ω_C ≥ κ_u ≥ w`. Either way `ω_C ≥ w`,
and Raft's Leader Completeness argument (thesis §3.6.3) gives the rest: if `C`'s last entry is of
`T`, `C` took it from `T`'s leader and its log matches that leader's through an index past `j`; if of
a later term `T′`, from `T′`'s leader, which held `e` (by induction on terms), and matches it through
an index past `i` (terms never fall along a log). So `C`'s log holds every committed entry. Its lost
entries then carry nothing committed that its log does not hold, and its mark ends. Election Safety
is untouched: `G` is a quorum, each member votes once a term (M2), `C`'s own vote included.

What the proof needs of the self-exclusion is the case `u = C` with `C` marked: `C` may be the only
member of `G ∩ Q`, and its log may lack `w` (`a_marked_log_that_may_lack_a_committed_entry_is_never_elected`;
with its own vote counted, `faults_at_rest_*` and the directed tests commit a second entry at an
index, and `MarkedSelf.cfg` must be refused). What it needs of the voters' judgment by the mark is
`u ≠ C` marked and lacking `w` (`MarkedWhole.cfg`, and the same tests mutated).

**Which configurations, which marks.** The argument covers every configuration hyper-raft's change
protocol makes on the classic track: one voter added or removed by one entry, and a joint
configuration entered and left by `ConfChangeV2` (a candidate counts a quorum of each half without
itself). A fast group's marked member does not campaign: a fast commit counts what a voter holds
beside its log, which a lost frame takes with it and no mark names. Marks are suffix marks: what a
log may lack is its tail past `ω_u`, through `μ_u`. A damaged frame with intact frames after it
(PAR's Figure 4(b) as drawn, a faulty entry below good ones) is a hole, which hyper-log does not
report today (it refuses to open such a log, §5); the schedules' disk cuts at the first damaged
entry and marks through what it held (§12), which makes a hole a suffix at the cost of the good
entries after it, then repaired by R-5.

**CTRL, mapped.** PAR's leader asks the voters about each faulty `⟨term, index⟩` and hears `have`,
`dontHave` or `haveFaulty` (§3.4.2–§3.4.3). With suffix marks the vote is that question for the
whole lost range at once: a grant (`κ_u ≤ ω_C`) is `dontHave` (no witness above `C`'s log), a
whole voter's refusal is `have` or more (its log goes past `C`'s), a marked voter's refusal is
`haveFaulty` (its mark covers what `C` lacks). Case 2, a majority of `dontHave`, is `C` elected
without its own vote, its lost entries discarded; case 3, wait on `haveFaulty`, is a refused
campaign drawn again. Case 1, fixing `C`'s entries from a `have`, is not needed: hyper-log names
only the last lost entry, `μ_C`, so a `have` is a voter `v` holding `μ_C`, whose log then matches
`C`'s lost range whole (Log Matching), and `ω_v ≥ μ_C`. Every voter that would grant `C` on its
mark, as CTRL elects it, then grants `v` (`κ_u ≤ μ_C ≤ ω_v`, `C` included), so `v` is a candidate the
rule admits, elected without copying anything to `C`. A partial fix (some lost entries from a
`have`, the rest discarded) needs each lost entry's identity, which hyper-log does not keep. PAR
names each faulty entry from identifiers stored apart; with the last's alone, the lowest term a lost
entry may have is `ω_u`'s, and a marked voter whose mark's term is below the candidate's lost
entries' cannot yet answer `dontHave`. A store that kept the first lost entry's term would let it
(§14).

**Where a group must wait.** A marked member of a group of one or two voters, or of a joint half of
two, is never part of a quorum of the others: the other alone may lack entries that the marked
member and a voter since removed committed under an earlier configuration, and only the operator,
rebuilding the marked member, can end the wait. Where every copy of a committed entry is lost, the
group waits for good, as PAR's does ("the system will remain unavailable", §3.4.2). The schedules
count both (`docs/raft.md` §3's R-7 row).

**By the log's precedence.** That a group with a member the rule admits elects rests on
the log's precedence, under which a voter refuses a candidate for priority only where it could be
elected instead, the only rule a consumer can set. Under raft-rs's precedence of length, which the
tests' build alone keeps to compare the core with raft-rs (`docs/raft.md` §3.3), a voter of higher priority refuses a candidate whose log is shorter however much more
current, and with a mark no member need be away for the group to elect no one: at 960 seeds of the
faults at rest (seed 740), the voter of the longest log, of an older term, refused the candidate of
the later term for priority, the marked voter refused it for its mark, and neither could be elected.
The schedules hold the rule's election to the log's precedence and count such a group under the
other as waiting (`tests/pipeline.rs`).

**The model.** R-7 changes who counts toward an election, which is what the TLA+ model checks, so
the model gains the marked member (`docs/models/README.md`): `Lose`, a member losing its log's tail
at rest and marking through its last entry; a voter judging by its claim (`Claim`); a marked
candidate's own vote uncounted (`Own`); the mark ending as the log reaches it or at election. Every
configuration before it has the states it had (`Losers = {}`); three new ones pass at two terms and
two indexes (three voters, a change by one voter, a joint configuration: 196,484, 76,173 and 909,876
states), and five must be refused (the candidate's own vote counted, voters judging by their logs,
and for each of the three the claim that no marked member is ever elected), counted by CI.

Ganesan et al.'s findings are the tests' checklist (research §5): every fault detected (checksums on
every record and payload, R-2's CRC-32C), crash and corruption never conflated, redundancy always
used before a member is given up, and no protocol path (election, catch-up) that spreads a local
loss.

### 5.3 Commits on entries held in memory (core step R-8)

The core's rule is `docs/raft.md` §3.7; the shell's part is small:

- **The promise is a hard state's.** hyper-log writes it with the term, vote and commit, under a
  record kind of its own (`HARD_STATE_HELD`, the promise's index and term after the commit), so a
  log of a group with no fates is the one it always was. The persist row has no room for it, only a
  flag that one was stated: a frame confirmed and then damaged restores the last index there is, of
  the row's term, and the core marks the member through it until its leader narrows the mark. A torn
  frame's promise was never durable, so none was answered for under it: the restore keeps the
  promise of the frames before. `Replica`'s write decision counts a moved promise as it counts a
  moved term or vote (`hard_of`).
- **The incarnation.** `Config::incarnation` must differ between a member's openings, so that a
  leader's end stated to one opening is never taken by the next. Where the owner gives none, the
  shell draws one at each `Replica::open` from std's hasher keys, which the operating system seeds
  once a thread and which advance at every draw: two openings in one process differ, and two
  processes' are independent.
- **Suspicion.** The owner's node-level detector says whom it suspects (`Replica::suspect`, `trust`,
  `restarted`); the shell passes each to the core's held count (`suspect_held`, `trust_held`) beside
  its elections, one stream per node pair for every group.
- **A planned stop.** `Replica::quiet_held` stops the member's held answers; once
  `Replica::held_settled`, no promise is stated, durable or out, and a member stopped then opens
  unmarked. A group whose members all stop so needs no narrowing to resume.
- **What leaves without a write.** Every drive takes `RawNode::light_now` after its `Ready`
  (`Replica::take_light`): the held answers, a leader's appends, and what the core commits, given
  to apply in place, whatever the writes out. A `Ready` waits for a place in the depth, and so,
  before, did all of these: a held commit came no sooner than the leader's next flush.

## 6. Bounds

Every hold has a bound derived from a quantity the system already has:

| Hold | Bound | Derivation |
|---|---|---|
| Writes out per group | the log's depth: `PIPELINE_FRAMES` (3) | A group's write is useful in each of the log's three pipeline frames (confirming, writing, gathering); a fourth cannot be written before the third flush from now and adds only waiting (Little's law, hyper-log `lib.rs`, mantle research/11 §4). hyper-log's `GROUP_SUBMISSIONS` becomes `PIPELINE_FRAMES` plus one for a compaction. A store that completes synchronously (slates') has depth one. |
| Unstable entries in the core | `Limits` (uncommitted bytes at a leader; at a follower the leader's inflight window to it, since nothing past it is sent before acknowledgement) | derived from what the owner states (`Limits::derive`, `docs/raft.md` §3.2): its transport's largest message, its group's members, the bytes a queue may hold |
| Persisted messages waiting on writes | the core's pending-message bound for each `Ready`, times the depth; recycled message vectors and entry buffers (`SpareBufs`, `SpareEntries`) | core `Limits` × depth (bounded `max_bufs`, `max_bytes`, `max_single`, and 2× `take` slack guard, cleared by `Raft::trim` + `LogStore::shrink_spares` when `Replica::reserve` needs room) |
| Committed entries behind the fence | one `Ready`'s committed page (`max_committed_size_per_ready`), and no more while it waits | R-6's apply pause |
| Committed entries applied in one drive | one page (`max_committed_size_per_ready`), or one entry larger than it | §7's quantum: the rest waits for the next drive, the core's apply paused |
| Committed entries waiting past a drive's page | the rest of the one range that crossed it, a page at most, and no more while they wait | R-6's apply pause: once they wait, no notice or `Ready` gives a range |
| Snapshot reports while stalled or fenced | one per member of the configuration | at most the members a configuration names (`Limits::members`, from what the owner states) |
| Reads | the core's read bounds (rounds are the core's since F43; the shell keeps none) | core `Limits` |
| Inputs while a write is out | none held: the core steps them | R-4 |
| Inputs while stalled for room | none held: refused `Stalled`, as the network may drop them, and retried by Raft (thesis §3.3: messages may be lost) | — |
| Applied entries the log holds, for an owner that compacts when due | the image it was last compacted to times the owner's expansion, twice that while a leader waits for a member that lacks them, and the entry that crossed it | Ongaro's thesis §5.1.2 and slates' wait (§6.1, R22) |

Memory is reserved before a transition from the owner's budget (focal's R28): an operation whose
reservation is refused changes nothing. The budget is a trait; mantle's and slates' owners pass one
that admits all, and the reservation then costs nothing on their paths (measured in §12).

The log's own bounds come from the same quantities: an owner states its node's and device's facts
(`hyper_log::Facts`: the block, the largest entry, the disk budget, the admission bound on groups,
the checkpoint cadence and what may be uncommitted, the cache) and `Config::derive` gives every
field by mantle `docs/design/raft-log.md` §2–§5. A segment's frame holds the largest entry alone; a
group retains two cadences and what is uncommitted, as the compaction rule below holds at most twice
its threshold; the queue admits `GROUP_SUBMISSIONS` writes for every group the node admits, so it
never refuses a handle's write for count. Facts that give no configuration are refused, typed
(`LogError::Unfit`), never clamped, and no caller copies the log's constants.

`max_segments` bounds the file, and the volume it lives on may hold less. An owner that shares the
volume with other writers hands the log a `hyper_log::Growth` (`Log::create_with`,
`Log::open_with`), and the file grows only as it admits: before a frame opens a slot past the
file's end the log asks it for the slot's segment, keeping at most two slots admitted ahead, since
the writer's decisions read only whether none, one, or two or more segments are usable. A refusal
is the bound reached and nothing else: the frame is answered `Full`, the groups compact, sweeps
run, and nothing is fenced (`LogStats::growth_refused` counts them). An admission is committed once
its slot is durable, and released when the write that grew the file fails (before the fence that
follows it) or when the log ends unused; at open the owner is told what the file's slots already
take, each a whole segment, before it admits any. Slots are reused and the file never shrinks, so
compaction releases nothing. The gate narrows a full volume's harm and does not end it: a write of
another owner outside it can still fill the volume, and the log's write then fails and fences as
before. Without a `Growth` the file grows to `max_segments`, as it always did.

### 6.1 When to compact (R22)

The owner compacts a group's log (`Replica::compact`), and the shell says when it is due
(`Replica::compaction_due`): by the rule of Ongaro's thesis (§5.1.2, "When to snapshot", pp.
54–55), once the applied entries it holds exceed the image it was last compacted to times an
expansion factor the owner states (`Compaction`). The thesis weighs the previous image because the
next one's size is unknown until it is written. The factor trades the disk's bandwidth for its
room: at `e`, an image is written for every `e` times its bytes of log, a share of `1/(1+e)` of what
the group writes, and the disk holds about `2 + e` images' worth at the most (the image in force,
the log `e` times it, and the image being written; the thesis's example is 4, a fifth of the
bandwidth and six times the state). slates states one. The owner knows what its disk and its
machine's images cost; zero makes a log due whenever it holds anything applied.

What is counted is the applied entries past the log's start, in the bytes the core counts an entry
(`EntryRef::encoded_bytes`, the wire's: what sending them to a member costs, against sending the
image). The count is kept as entries apply, each entry's share kept beside it in four bytes, and
walked from the log only at open (`Replica::compactable_bytes`); a compaction's start, once
durable, takes out the shares of the entries it let go of, oldest first, and reads nothing; an
install starts it at the image's point as it is written. Walked again from the log, the applied
entries a store's cache has let go are read from its device: focal's event bus, whose start is
its window's floor, hundreds of megabytes behind its apply point, read them back one page at a
time through the log's owner, behind its writes, 51 to 637 ms a page on the thread that serves its
heartbeats, and its followers were suspected (2026-10-19). The shares hold four bytes an applied
entry the log holds, a tenth of what the log keeps of each (`hyper_log`'s slot), charged to the
replica's budget, and give their room back by half once a quarter of it is used (a dynamic table's
contraction, Cormen et al., *Introduction to Algorithms*, §17.4). A compaction's start the log refuses changes nothing, and the log stays due
for the owner to ask again (§2.4). The image is the one the shell made at its last compaction (the
snapshot it serves members behind the start), the one it installed, or at open, the image of what
the member opened with, as its machine states it without making it (`StateMachine::image_bytes`),
so that a group formed holding state, as a range split from another is, is weighed against that
state and not against nothing. A log compacted before the open serves a lagging member only by
snapshot, and the shell prepares it the first time the core asks for one (`Replica::prepare_asked`,
which on an unstalled leader serves waiting peers immediately so a quiet suspicion-elected group
never waits for a tick or proposal): opening never images the whole state machine, which for a
database of 10 GiB took 10 GiB of memory and its full read (Amphora's audit §7.6). A machine that
keeps no image is never due.

A leader waits while a member lacks what it applied, as long as the log holds no more than twice the
threshold. slates measured a leader that compacted the moment a majority held its entries: it sent
the third voter of three a whole image in place of the round it lacked, at every compaction, so
that the third never compacted itself (slates `fold.rs`, 2026-09-28; `docs/benchmarks.md`, "When a
log is compacted (R22)", reproduces it here). Past twice the threshold the log is due: a member that
far behind, or gone, takes the image and cannot pin the log, which holds at most `2e` images' worth
of applied entries beside what is not yet applied. While a start is out (a compaction or an install
under way) the log is not due, as `compact` waits for it.

A state machine whose state is on disk makes a new image as it applies (thesis §5.2), and its log
could go as soon as what it applied is durable. Here each compaction prepares the image a member
behind the start is sent, and the rule bounds what those cost. The rule is the owner's to follow:
one that compacts for room (§2.4), or on its own schedule, may.

### 6.2 A frame's confirmation is a second durable write

hyper-log answers a frame only once a later durable record confirms that its flush completed: the
next frame's persist record, or, when no frame follows, a confirmation written over the frame's own
record (mantle `docs/design/raft-log.md` §6, step 5). In a closed loop, which is how replicas write
(each waits for its answer before it writes again), no frame ever follows another, so every frame is
confirmed on its own: two durable writes a frame at every load (`docs/benchmarks.md`, "hyper-log:
the flushes an append costs"). Three ways out were weighed (2026-10-07):

- **One ordered flush for the frame and its record** cannot be exact. Cut the power during that
  flush, and recovery may find a record that verifies beside a frame that does not, and the bytes are
  the same whether (i) the flush never completed, the frame never answered (a torn tail, cut
  silently), or (ii) it completed, the frame was answered, and the frame was damaged at rest (to be
  restored and marked uncertain). That is AGL+18 §3.3.3's ambiguity of the last entry, which the
  confirmation exists to close. Both ways out of it were tried: answering at the frame's own flush and
  taking (ii) for a torn tail lost an acknowledged entry without a mark (the audit's S01, round
  three); marking every such frame uncertain left groups that could elect no one after a power loss
  tore a leader's and a follower's frames alike (raft-log.md §6). A checksum in the record names
  which frame it is about, not whether that frame's flush returned.
- **A confirmation that waits for the next frame** keeps the rule, but in the closed loop the next
  frame comes only after the answer it waits for: it would wait on a timer, adding latency, and save
  no write.
- **The confirmation as one durable write** keeps the rule (it is still written after the frame's
  flush returned) and costs less: on Linux, a confirmation goes with `pwritev2(..., RWF_DSYNC)`
  (`BlockFile::write_durable_at`) across both direct and buffered files, latching off on runtime
  `EOPNOTSUPP`, `EINVAL`, or `ENOSYS` fallback; on a direct file this goes as a FUA write where
  the device advertises FUA and the write is an overwrite, so the device's whole cache is not
  flushed for one record. On Windows, `DeviceFile::open` opens a paired
  `FILE_FLAG_WRITE_THROUGH` handle (`ReOpenFile`) for `write_durable_at`. `LogStats::durable_writes`
  counts durable writes that succeeded on their own, `durable_fallbacks` (together with `flushes`)
  counts falls back to a write and `sync_data()`, and `flushes` counts the rest; where a Linux
  device has no FUA the kernel flushes inside `RWF_DSYNC` invisibly. A FUA write is not cheaper
  than a flush on every drive: on a consumer NVMe drive (a Samsung 9100 PRO, fio on a btrfs file
  written in place) a 4 KiB `O_DSYNC` write took 4.3 ms at the median and a 4 KiB write and
  `fdatasync` 2.9 ms, so each confirmation made durable on its own cost a frame 1.4 ms more than one
  written and flushed. The device makes each confirmation the cheaper of the two ways it has measured
  on its file (`Device::confirm`): the durable write first, as it was the only way; the write and
  flush judged by its own mean once taken, by the frames' record write and flush before; each mean of
  every sample since the log opened, so no constant weighs them, and a way not taken keeps its mean
  until the other's passes it. `LogStats::flushed_confirmations` counts the confirmations written and
  flushed by that choice.
- **Barriered solo confirmation** closes the closed loop on one flush where the file supports
  write-ordering barriers (`BlockFile::barrier_data`): on macOS regular files this issues
  `fcntl(F_BARRIERFSYNC)` (latching `Barrier::Unsupported` on `ENOTSUP`, `EOPNOTSUPP`, or `EINVAL`),
  and barrier-capable simulated media (`SimFile::with_barriers(true)`) model the same ordering
  contract. After writing a solo frame and its persist record (`!more` after checking
  `Device::follows`), `Device::frame_barriered` issues `barrier_data()`, writes the frame's
  confirmation immediately without flushing first, and executes one `BlockFile::sync_data()`.
  Unlike the unbarriered single flush rejected above, the barrier forbids the drive or kernel from
  making the post-barrier confirmation durable ahead of the pre-barrier frame and persist record, and
  `Device` defers publishing `Completion::Frame` and answering all durable callers (`before` and
  `these`) strictly until that single `sync_data()` succeeds. On crash, either `confirm` never
  reached stable media (an unacknowledged torn tail, not marked uncertain) or `confirm` is durable
  and guarantees the pre-barrier frame reached the medium ahead of it. `LogStats::barrier_confirmations`
  counts these barriered solo frames (each also counting once in `flushes`).

A frame not confirmed is the torn tail when it does not read, and an unacknowledged suffix when it
does; neither is restored or marked. A frame whose flush failed, but every sector of which reached the
medium, is the second: no one heard it was durable, as after a crash between a write and its answer.
An unconfirmed last frame keeps its term and vote; its commit is not kept; its entries are a suffix no
one acknowledged, which a leader may overwrite (Raft, §5.3). Whether the file's end falls inside such
a frame changes nothing (§6.3).

### 6.3 A slot is written whole ahead of its frames, while the log idles

On Linux's ext4 and XFS, a write past a file's size, or into an extent allocated and not yet
written, changes metadata the file system's journal must commit at the next flush: the size, or the
extent's conversion from unwritten to written. `fallocate(2)` leaves its space unwritten ("Allocating
disk space": the range reads as zeros and is converted on its first write), and the kernel's direct
I/O path issues no FUA write, and commits the journal at a `RWF_DSYNC` or `fdatasync`, for a write
that extends the file or lands in an unwritten extent (fs/iomap/direct-io.c). So every frame that
grew the file paid a journal commit, a third device flush an append in the bench's closed loop, and a
frame's confirmation could not be a lone FUA write.

A slot the file grows by is therefore written whole with zeros ahead of its first frame, where the
file says it pays (`BlockFile::fills_new_space`: a direct file on a file system that allocates in
place and journals the allocation, ext2, ext3, ext4 and XFS by statfs(2)'s `f_type`, asked once at
open; and the simulator, which stands for it): the first slot at the log's creation, and each later
one by the owner while the device has nothing else to do (`Owner::fill_ahead`, `device::Job::Fill`).
The owner writes the slot past the file's last a piece at a time, each piece no larger than the last
frame's writes, so a frame that comes while a piece is written waits no longer than behind another
frame, and flushes the slot with its last piece; the slot's admission (§6) is held then, once, and
not again when a frame opens it. Every frame in a slot so filled is an overwrite of written blocks
inside the file's size, a flush of the device's cache alone. A slot reused is written already and is
not filled again, and nothing is filled ahead while a freed slot would be reused first. Only under
`Waits::Measured`: whether the device is idle depends on when submissions arrive, and under
`Waits::Never` (the replica simulation, the recorded-seed equivalence) nothing the writer does may.

A frame that opens a slot not yet filled writes no zeros: it writes into the slot as into any
unwritten space, and its flush commits the journal as before. A fill a frame overtakes stops there,
what it filled staying written; the rest of the slot is written by its frames. The zeros were first
written by the frame that opened the slot, under its own flush (2026-10-07), and every frame behind
it waited for a whole segment of zeros: on CI's ext4 (the runners' `MSFT NVMe Accelerator`), focal's
event bus at 10,000 records a second waited 23 ms at p99 for a write to be issued, and its closed
loop was disk-bound at 183,000 and 293,000 records a second. With no zeros at all the same runner
did 511,000 and 592,000 (2.8x and 2.0x) and its 10,000/s p99 fell from 24.4 to 3.7 ms, while at
1,000/s, where the device idles, the zeros had kept p99 at 2.3 ms against 5 to 17 ms without them
(focal's A/B 39436443557, `docs/benchmarks.md`, "zeros ahead of the frames, in pieces"). Written
only in the time the device has spare, a slot is filled where that is cheap, and under load its
frames pay the journal's commit instead of a segment's write. A fill whose write or flush fails
fences nothing (the owner fills only with every frame confirmed, so the failure reports the zeros
alone): the slot is not filled ahead again, and its frames write it. The zeros, the pieces and the
fills are counted (`LogStats::zeroed_bytes`, `fill_pieces`, `fills`, `fill_failures`, §13.1).

Nowhere else are they written. A file system that writes every block out of place by design
(f2fs, bcachefs) writes a block written ahead again elsewhere, and one that keeps nothing (tmpfs)
commits nothing; on macOS's APFS they bought nothing (docs/benchmarks.md, 2026-10-07). On btrfs,
its log files written in place, they were measured and dropped: focal's event bus, each node's log written in place on fedora's NVMe, a new
log a node, three interleaved rounds at its closed-loop ceiling, 1,000 and 10,000 records a second
(docs/benchmarks.md, "zeros on btrfs, measured and dropped"). With the zeros, 1.88 GB of each node's
5.7 GB at the ceiling were zeros and the log wrote 193 to 211 bytes a node for each record; without
them 132 to 139, the batch's own 132; the commits' median wait (each node's
`LogStats::commit_wait`) was 23 to 27 ms both ways at the ceiling and 21 to 38 ms both ways at
the two rates, so nothing paid for a third of the drive's writes.

- **btrfs writes the file in place.** btrfs copies a file on write by default: every overwrite of
  a written block takes new extents from its free-space bitmaps and sums btrfs's own checksums of
  the data, so the argument above (an overwrite is a flush of the device's cache alone) held there
  only once the file is written in place. The file is marked so (`FS_NOCOW_FL`, chattr(1)'s `C`)
  as it is opened while still empty (`DeviceFile::open`), before its first byte, the one time btrfs
  takes the mark: btrfs leaves a file with a byte in it as it is, without an error. The open is the
  place because a log's file grows by its writes and is never preallocated, and its owner may make
  it first and open it without `create` (focal's bus does); the mark first went on
  `DeviceFile::preallocate`, which the log never calls, and a bus node's file was found unmarked
  (`lsattr`, 2026-10-19). `DeviceFile::written_in_place` says whether a file is marked. The log sums
  and seals its own records, so nothing btrfs checked is left unchecked. An event-bus node on btrfs
  had spent 6 to 25% of its CPU in the free-space search on its log's I/O thread (focal on fedora
  under perf, 2026-10-19); systemd's journal marks its files the same way. A file system that is
  not btrfs is not asked.
- **Recovery is unchanged by the zeros.** A frame is read only where its block begins with the frame
  magic and a segment's header only where its block begins with the segment magic; neither magic
  has a zero byte, so a zeroed block is no header and reads as the end, as the file's end does
  (`recover::Reader::frame_at`). A power cut anywhere in a growing frame's writes, the zeros' among
  them, leaves a log that opens with what it acknowledged (`tests/preallocate.rs`).
- **What the file's length no longer does.** While frames grew the file, a frame whose flush failed
  could be cut by the file's end falling inside its block. Inside a filled slot such a frame, if every
  sector of it reached the medium, verifies and is kept, as it would be in a reused slot: a failed
  flush leaves its writes' durability unknown, and an unacknowledged write may survive. What was
  acknowledged survives either way.
- **Accounting.** The zeros fill the segment the growth gate (§6) admitted for the slot: the gate
  already reserves whole segments, and `held` at open counts them.
- **Where it pays.** Measured on Linux: the device's flushes an append fall from three to two, and
  appends a second rise by about 70% (`docs/benchmarks.md`, "a slot written whole before its frames").
  On macOS the zeros showed no gain and a growing frame's 16 MiB of zeros cost a 100 to 200 ms answer,
  so it stays off there, and on Windows, unmeasured.
- **Written ahead in pieces (2026-10-20).** A fill ahead written as one write and flush of a whole
  segment was built and measured first (`log-zero-ahead`, 3d2b22d, 2026-10-07) and dropped: about
  5 ms on Linux in Docker's VM at 16 MiB, and a frame arriving during it waited for all of it
  (appends that grew the file averaged 6.5 to 7.1 ms against 4.8 to 5.6 ms inline with 1 ms between
  appends). In pieces no larger than the last frame's writes, the most a frame waits is a frame's
  write. A reopen also searches a filled slot block by block for a frame of a lost header
  (`recover::lost_headers`), about 1.5 ms. Growth is not off the hot path in steady state as was
  argued then: a log grows until it holds what its retention keeps, and focal's bus nodes on CI grew
  their logs by 1.65 GB each in a 40-second closed-loop run (focal compare run 39402276086), every
  slot of it opened under load.

## 7. Threading and ownership

No thread per group, no `Arc`, no lock (`CLAUDE.md` §1). A node runs a fixed set of owner threads
(mantle node.md's shards; focal's session owners); each owns its replicas in an arena by
generational handle, each replica owning its core, its state machine and its group's log handle.
Each device's log runs its owner and device threads (hyper-log), later its issuer. The shell never
blocks: a write is submitted with the owner's waker (`GroupLog::submit_waking`; focal's
`notify_persisted`, F45) and the owner drives the replica when woken, so one flush serves every
group its owner submitted before it (the commit group, research §2), and nothing polls on a timer.
The owner shares itself among replicas by deficit round robin with a quantum of one `Ready`'s work
and one page applied (mantle's `DRIVE_BUDGET`, Shreedhar and Varghese Theorem 4.5). Applying runs on the owner, as the
state machine is the replica's own; CockroachDB and etcd move application to other threads, which
here would need shared ownership of the state machine, and whether apply time ever exceeds what a
quantum allows is measured before any such split (§13).

An owner thread claims its groups from its device's log through a `LogOpener` (`Log::opener`):
the log's inbox and parameters, cloned, without the log's threads, which the `Log` alone owns and
joins when it closes. Owners spawned for the node's life, and an owner that places groups at
runtime, hold one each; a claim through an opener is the log's claim, refused `Claimed` while
another handle holds the group, and every call answers `Closed` once the log has closed.
`GroupStore::claim` and `remove` take either, through `LogGroups` (focal 27 §15.8, where focal's
owners move onto hyper-log). A group stopped and opened again at once is given to its new handle
only once the log has answered every write the old one sent: before, a claim made while a
compaction was still out was given the group without it, and the replica's open read entries the
log had let go, `Compacted` (focal, 2026-10-12; hyper-log `ORIGIN.md`, "A group claimed again waits
for its dropped handle's writes").

Every call into the core and the state machine runs inside an unwind boundary (focal's
`guarded_in`): an unwind fences the replica and is reported, never propagated (mantle `CLAUDE.md`
§1). The core does not unwind; the state machine is an application's.

## 8. Composition

**hyper-timing (L-2, built).** The core elects by suspicion (`docs/timing.md` §2.8): it campaigns
when it trusts no leader, after the election law's randomized delay, and takes no ticks; the shell
opens a core so when its owner says so (`Settings::elections`), and gives it no tick (an owner on
ticks, below). The owner tells a replica what its
node's detectors believe (`Replica::suspect`, `trust`, `restarted`) and its group's measured timing
(`Replica::set_timing`); `drive` wakes the core at the owner's clock, and `Driven::wake` and
`Replica::deadline` say when to drive again though nothing arrives, none for a group with nothing in
flight. The clock is the owner's monotonic clock in nanoseconds, a `u64`, as the core's and
hyper-liveness's are (`docs/timing.md` §2.9: one type a simulated world drives every sans-io crate
by; an owner with an `Instant` converts at its edge). The node's liveness stream (L-3) is wired by
the owner: `Owner::pairs` keeps the stream told which peers each replica's group has (called after
every drive, it tells an unchanged configuration in place and allocates nothing: `tests/pairs.rs`),
`Owner::believe` takes each of its changes to the replicas with a member on that node (a
suspicion, trust again, a restart to `Replica::restarted`), `Owner::measure` derives each group's
timing from what the stream measured (`Replica::measure`) and charges every pair its groups'
expected election (`docs/timing.md` §2.9: a pair never charged never configured), and
`Driven::flushed` is the flush each heartbeat proves (`crates/hyper-durable/tests/liveness.rs`).
The stream's run (`hyper_liveness::Settings::run`) is the node's, not the shell's: a count of the
node's starts it keeps whole beside its other records and raises before the stream's first
heartbeat, so runs are ordered and a superseded run's heartbeat is refused (`docs/timing.md` §2.8,
"A restart"); the shell has no record of the node's starts (its `Kind::Start` is a compaction's new
start of one group's log), and a node's replicas come and go. The shell holds the core's campaigns while the member is stalled
(`RawNode::hold_campaigns`); the core holds them itself while the member is marked (§5.1) or a
committed change is unapplied.
It does not withhold the detectors' words, as the plan here said it would: a marked follower that
kept trusting a leader its detector suspected would refuse every pre-vote for that leader's group,
and a group whose other voter is a candidate could not elect; words change nothing durable, so a
stalled member takes them too, and a fenced one takes nothing, its owner telling the reopened
replica what its detectors believe. A vote's latency is a flush (I1), which the ballot charges as
the mean flush (`Flushes`): the shell feeds that fold with each hard-state write's
submit-to-durable time, on the owner's clock passed into `drive`. A node heartbeats only after its log took a write and a flush
within the period (`docs/timing.md` §2.1, L-3): the log's completions are that evidence.

**Ticks, until each owner elects by suspicion.** focal elects on ticks until its timing and
liveness step (focal 27 §14), and mantle until its owner carries the node-pair stream (§11, D-1).
The shell runs the core's tick path as an owner's setting (`Settings::elections`):
- It is fixed when the replica opens and never changed while it runs. On ticks the shell refuses
  the detectors' words (`suspect`, `trust`, `restarted`, `set_timing`), as the core does
  (`ticks_and_suspicion_do_not_mix`): there is no mixed mode.
- The owner ticks it once a period (`Replica::tick`), and may send a leader's heartbeats between
  ticks (`Replica::beat`) and set the randomized election timeout from its own pace
  (`Replica::set_randomized_election_timeout`), as focal-consensus's `DurableNode` does.
- A stalled replica is not ticked: a member that cannot persist takes no part. The ticks it missed
  are never replayed, for mantle's replay of them was a defect (§10).
- A replica whose writes are out is ticked as its owner's period comes, its core campaigning as its
  clock says; each campaign supersedes the vote requests of the one before that have not left
  (`crates/hyper-raft/ORIGIN.md`, "A campaign supersedes the requests still waiting"), so a member
  whose device held its writes through many timeouts sends at most one campaign's requests for each
  write it had out and its last campaign's when the device goes on: before the rule, mantle's range
  group sent 234 requests after a hundred of the longest timeouts with three writes out.
- `Replica::deadline` says nothing of ticks, which the owner's period drives.
- It goes once the last owner elects by suspicion.

The core's semantics on ticks are raft-rs's, which the differential holds it to. focal's election
suites run on the shell to show that its own (pre-vote, check-quorum, the timeout from its pace)
are unchanged.

**hyper-transport.** Messages leave as the shell releases them; the transport may lose or reorder
them, which Raft tolerates. A message from the network is bound to its authenticated sender before
the core sees it (focal's `step_authenticated`). Snapshots go on the bulk class and their stream's
fate is the `report_snapshot`. The window a leader keeps in flight to a member is what the path
to it carries over the two round trips a lost append takes to repair, twice the transport's
congestion window to it (`hyper_timing::inflight_window`; mantle note 32 R16, focal 27 §11): the
owner says the window's carriage as the transport's measure moves (`Replica::set_carriage`), and
the shell passes the rule's window to the core (`set_inflight_bytes`).

**hyper-log.** The shell is generic over the log (§9); hyper-log is the disk implementation. The
replica tells its store, as it opens and at the end of every drive, the index after which it will read
entries back (`LogStore::keep_after`), and counts what the store keeps for it (`LogStore::kept_bytes`)
with what it holds, so its owner's budget bounds it. hyper-log's store keeps, in the group's handle,
the entries after that mark whatever the group's share of the log's cache (`GroupLog::keep_after`): a
leader's entries are durable at its own write and committed at its followers' answers, and by then the
core has let them go, so its apply reads each back, from the handle, never through the log's owner and
its device (focal, 2026-10-12: 57% of a session owner's time on those reads at 5,000 writes a second,
its share 64 KiB a group).

The mark is what the replica has yet to apply, and on a leader, below it, what a member in `Replicate`
has yet to acknowledge, while its next index is past the apply point: everything up to the apply point
was sent to it then and is in flight, within the window the leader sends it ahead, so a resend after a
loss or a refusal reads from the handle too (focal's question, 2026-10-12). A member whose next index
is not past the apply point, whose window filled and stayed full while the others went on, or one that
probes or takes a snapshot, holds nothing: a stalled member pins no more than was in flight to it, and
from the moment the apply point passes what was sent it, nothing at all. The mark only rises, so a
member that falls behind holds it again from where it stands once it is caught up past it. Held after
every leader drive against the leader's own tracker (`tests/keep.rs`), and red with the follower half
taken out. The two methods have no defaults: a store says what it does with the mark, and a wrapper
passes it on, where a default that did nothing let a wrapper drop it unseen.

A member whose next entries are at or before the mark and gone from the handle is caught up from the
log's file without the replica or the log's writes waiting on the read (`LogStore::catch_up`,
`LogStore::entries_or_catch_up`; kiln, 2026-11-06: a reconnecting runner's catch-up read held the log's
one-job device and its owner's thread, and its leader's writes and its other members' appends waited
for it). The core's read of such a page is answered `LogTemporarilyUnavailable`, which leaves the
member's progress as it was, and the store opens a run there: the entries one read of the log gives
from that index, read by hyper-log's fetcher on a second handle to the file, by positioned reads, off
the device and off the owner's thread, one run of the group's at a time. The run's answer wakes the
owner; at the end of the drive it woke, the replica has the core send each member whose next index a
read run holds its page (`RawNode::send_append`), and the page the core takes opens the run after it,
read while this one is sent and kept until the member reaches it. Any other run that holds no
member's next index goes; a run read before the log's entries there were replaced, its last entry's
term no longer the handle's, is read again. Every
other reader of `LogStore::entries` is answered at once, as before, and so is a store that takes
neither method, by their defaults. Held by `tests/catch_up.rs`: a learner 8 MiB behind whose first
read is held at the file while its leader writes 32 entries, each durable, applied and taken by the
other learner while the read is held, and the learner caught up page by page once it is let go; on
the old code the writes waited for the read.

## 9. The API

```rust
/// Where a group's writes become durable: hyper-log's group handle, a RAM publication.
pub trait LogStore: hyper_raft::Storage {
    /// Writes this store gives a group at once (§6).
    fn depth(&self) -> usize;
    /// Copies `write` into the store's buffer and returns once it is on its way; the waker is
    /// woken when its answer comes. Refused writes changed nothing.
    fn submit(&mut self, write: &Write<'_>, waker: &Waker) -> Result<(), LogRefusal>;
    /// The oldest write's answer, if it has come.
    fn poll(&mut self) -> Option<Result<(), LogFault>>;
    /// What the store found of this group when it opened (§5).
    fn health(&self) -> Health;
    /// The index after which the replica will read entries back, which a store that keeps
    /// entries in memory keeps whatever its own budget (§8); no default.
    fn keep_after(&mut self, index: u64);
    /// The bytes the store keeps in memory past its own budget for that, which the replica's budget counts.
    fn kept_bytes(&self) -> u64;
    /// Visits durable `[start, end]` entry batches cleanly sized within `limit` (`max_size`).
    fn visit_batches<'a>(&mut self, ...) -> Result<..., ...>;
    /// Drops any pooled spare entry buffers so memory pressure can reclaim them alongside `Raft::trim`.
    fn shrink_spares(&mut self) {}
}

/// What the shell asks of a state machine.
pub trait StateMachine {
    type Answer;
    fn apply(&mut self, entry: &EntryRef<'_>, answers: &mut Vec<Self::Answer>) -> Result<(), Fatal>;
    /// Applies a contiguous slice of normal committed entries (defaults to looping [`Self::apply`]).
    fn apply_batch(&mut self, entries: &[EntryRef<'_>], answers: &mut Vec<Self::Answer>) -> Result<(), Fatal>;
    /// The change as its entry stated it, and the configuration it left.
    fn apply_change(&mut self, at: Point, change: &ConfChangeV2, configuration: &ConfState)
        -> Result<(), Fatal>;
    /// The index and term a restart opens at (§4.3).
    fn durable(&self) -> Point;
    /// Whether a member acts on this entry at its next start (§4.1).
    fn acts_at_start(&self, entry: &EntryRef<'_>) -> bool;
    fn image(&mut self, at: Point) -> Result<ImageSource, Fatal>;
    fn install(&mut self, image: ImageSink, at: Point) -> Result<(), Fatal>;
    /// The bytes `image` would write now, or none for a machine that keeps no image (§6.1).
    fn image_bytes(&self) -> Option<u64>;
}

pub struct Replica<L: LogStore, M: StateMachine, B: Budget = Unbounded> { /* core, writes out, C_d */ }

impl<L: LogStore, M: StateMachine, B: Budget> Replica<L, M, B> {
    pub fn open(config: &Config, log: L, machine: M, budget: B) -> Result<Self, OpenError>;
    pub fn step(&mut self, message: Message) -> Result<(), ReplicaError>;
    /// What the node's failure detectors believe of a member's node (timing step L-2).
    pub fn suspect(&mut self, member: NodeId) -> Result<(), ReplicaError>;
    pub fn trust(&mut self, member: NodeId) -> Result<(), ReplicaError>;
    pub fn suspect_held(&mut self, member: NodeId) -> Result<(), ReplicaError>;
    pub fn trust_held(&mut self, member: NodeId) -> Result<(), ReplicaError>;
    pub fn restarted(&mut self, member: NodeId) -> Result<(), ReplicaError>;
    pub fn hold_apply(&mut self, held: bool);
    pub fn apply_held(&self) -> bool;
    pub fn grow_members(&mut self, members: usize) -> bool;
    pub fn set_max_size_per_msg(&mut self, bytes: u64) -> Result<(), ReplicaError>;
    pub fn set_quiet(&mut self, quiet: Duration);
    pub fn quiet(&self) -> Duration;
    /// The group's span and round tail, from hyper-timing's law over the measured paths.
    pub fn set_timing(&mut self, timing: Timing) -> Result<(), ReplicaError>;
    /// When to drive though nothing arrives; none for a group with nothing in flight.
    pub fn deadline(&self) -> Option<u64>;
    pub fn propose(&mut self, context: Vec<u8>, data: Vec<u8>) -> Result<(), ReplicaError>;
    pub fn propose_batch(&mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), ReplicaError>;
    pub fn recycle_messages(&mut self, messages: Vec<Message>);
    /// The index proposed for. One another entry takes comes back in `Output::displaced`: no
    /// member applies it, and its proposer proposes it again or says it was not taken.
    pub fn propose_fast(&mut self, context: Vec<u8>, data: Vec<u8>) -> Result<u64, ReplicaError>;
    pub fn read(&mut self, context: &[u8]) -> Result<(), ReplicaError>;
    pub fn change(&mut self, change: &ConfChangeV2) -> Result<(), ReplicaError>;
    pub fn transfer(&mut self, to: NodeId) -> Result<(), ReplicaError>;
    pub fn report_snapshot(&mut self, to: NodeId, arrived: bool) -> Result<(), ReplicaError>;
    /// §2.2. Fills the owner's buffers, which it reuses: no allocation in a steady state.
    pub fn drive(&mut self, now_ns: u64, waker: &Waker, out: &mut Output<M::Answer>)
        -> Result<Driven, ReplicaError>;
    pub fn compact(&mut self, keep: u64) -> Result<(), ReplicaError>;
    /// Whether the log is due to be compacted by the owner's rule (§6.1).
    pub fn compaction_due(&self, rule: Compaction) -> bool;
}
```

Errors are the core's three kinds and the shell's three states: refused (nothing changed),
`Stalled` (waiting for room, §2.4), `Fenced` (a failed write; reopen), and fatal. mantle's
`begin`/`drive`/`wait_persisted` and focal's `try_drain`/`drain`/`sendable`/`wait_persisted` collapse
into `drive` and the waker: with readies ahead of persistence there is nothing to finish
separately. A blocking owner (a test, a single-group tool) waits on its waker.

`Write` borrows the snapshot point, entries, proposals and hard state from the core in place
(`RawNode::to_persist`); the store copies them once, into its frame.

## 10. What comes from each project

| From | Taken | Why |
|---|---|---|
| mantle | the shared device log as the store; leader sends before its write (R31); a stall that waits whole and a member that takes no part while stalled (R33); fencing on a failed write; open-time repair of install and commit; uncertainty marks, vote judgment and rebuild under a new identity (R34); one `Ready`'s work as the scheduling quantum; never polling a write just submitted | the log is measured against the other two (`docs/benchmarks.md`, "hyper-log against mantle-log and focal-log": focal-log at 13–69 % of mantle-log's rate, hyper-log above mantle-log's median at 11 of 15 points); the repair rules are PAR's and survived 20,000 simulated seeds with damage at rest (replica.md §5) |
| focal | the commit rides the next write; `commit = last` in a sole voter's append; a quiet group's commit written after a period; configuration changes and restart-acted groups applied only on a logged commit (F17, generalized by `C_d`); budgets reserved before transitions (R28); the unwind boundary (R27); decoder floors (R29) and checkpoint images as state-machine features; the owner woken by the log's answer (F45) | each is a measured or SIGKILL-found fix (focal 27 §9); a volatile state machine needs the logged commit |
| slates | a store that completes synchronously is a depth-one `LogStore`; out-of-order acknowledgement within a term needs its window slots in the write before the acknowledgement (R17, I2); the thesis's compaction rule as the shell's policy (R22) | slates' explorer and models back them (note 32 §2.13) |
| literature | readies ahead of persistence with an unstable log true to its name and the ABA guards (etcd, raft-rs); apply before local durability on a leader (TiKV, DeWitt); targeted entry repair and leader-side recovery (CTRL) | research §2, §3, §5 |

Rejected: mantle's held messages and ticks (no longer needed, and the tick replay is a defect);
focal's `PersistencePending` refusal (the same); mantle's one read round out at a time (focal
measured the cost; rounds are the core's since F43); focal's whole retained log in memory (the
log's cache and fetches replace it); slates' whole-state publication per transition for a disk log
(cost linear in the retained log; kept only as slates' own RAM store, where compaction bounds it and
slates measured a delta format not worth a second recovery path).

## 11. What each consumer changes

- **mantle (D-1).** `RangeMachine: StateMachine` holds the engine and layer: `apply` is
  `apply_entry`; `durable` returns the engine's durable index with its term, which the engine now
  keeps beside the index; `acts_at_start` is false for its layers. The replica's `Held`, `Rounds`,
  `Staged`, `commit_applied`, `complete_install` and repair move into the shell or go.
  `configuration_known` counts each voter's durable commit, which the core's answers carry since R-6
  (§4.4); mantle's replica is to tell the core the commits it writes beyond its `Ready`s' hard
  states with `commit_durable`. First test: kill a member inside the window between a replacement's
  commit and its logged commit, in the range simulation and on real processes; it fails today if
  the hole of §1 is real.
  It elects on ticks (§8) until mantle's owner carries the node-pair stream.
- **focal (D-2).** Designed with F-1 as one step (focal 27 §15, reviewed by focal's session on
  2026-10-03). `DurableNode` becomes a `Replica` over hyper-log, one log per data directory:
  - its memory budget is the `Budget`;
  - `apply_on_written_commit` is `acts_at_start` for every entry of a control group;
  - `PersistencePending` goes, and with it the owners' ingress queues for it;
  - each group's image and records (identity, fast track, decoder floor and transition) are files
    of their own, ordered by rules rather than written together;
  - focal's store wraps `GroupStore` and holds the first entry that needs a successor decoder
    until the floor's record is durable (`Fault::Held`, §2.4);
  - it elects on ticks (§8) until focal's timing and liveness step.
- **slates (X-1).** A `LogStore` over its anchor publication, depth one, `submit` publishing and
  `poll` answering at once; `SavedRaft` carries what the core's `Storage` and `InitialState` read.
  Its groups are re-founded (owner's decision 9).
- **The core.** R-4 (readies ahead of persistence; built, §2.1), R-5 (a lost-entries refusal
  regresses a member's progress; built, §5.1), R-6 (an apply pause; a leader's own-term entries given to apply
  before its write is durable; the durable commit carried in answers; built, §4.4), R-7 (CTRL's
  leader-side recovery; built, §5.2).
- **hyper-log.** `GROUP_SUBMISSIONS` from `PIPELINE_FRAMES`; health per group; a damaged frame
  reported as marks through its range for the groups it touched.

## 12. Tests

- **Durability windows, enumerated.** The simulation numbers every durability event of a run (a
  submit, a part durable, a flush, a confirmation, a state-machine persist, a message release) and
  crashes a member at each in turn, not only at random: between a leader's early send and its own
  write; between a follower's write and its acknowledgement; inside a multi-part write; between a
  commit known and a commit logged, with a configuration change and with a restart-acted entry
  behind it; between a state machine's install and the log's start; between a leader's
  apply-before-durability and its own write; inside a compaction. A durability oracle checks every
  released message against the sender's `D` at release (I1–I3) and every applied entry against I4–I5.
- **Recorded seeds.** mantle's range simulation (`MANTLE_SIM_SEEDS`, linearizability per key by
  WGL, every put once, the same rows everywhere, every mark ended) and focal-consensus's simulation
  suites run on the shell. Ready sequences differ by construction (readies now overlap), so the gate
  is the outcome: the same committed entry at every index on every member, the same answers, the
  same rows, every invariant of each suite. `docs/raft.md`'s fast-track seeds run with readies
  persisted at random lags.
- **F17's two cases** on every consumer's shape: a founder that removed its only peer elects itself
  after a kill inside the window; a restart-acted entry never regresses across a kill.
- **Faults at rest** (Ganesan et al.'s checklist, research §5): a flipped bit in each kind of record,
  the last frame and an earlier one, a lost write, a misdirected write; every fault detected, every
  marked member repaired in place by entries (R-5), every damaged one rebuilt, and Figure 4(b)'s
  schedules electing a leader once R-7 is in. As built for the core (`crates/hyper-raft/tests`): the
  schedules' disk keeps a checksum beside every entry and verifies it when the member opens
  (`Disk::verify`), cutting at the first mismatch and marking through what it held; a fault is a
  bit flipped in an entry of the last write or an earlier one, or the last writes lost though
  acknowledged with their persist record kept (`Fault::Flip`, `Fault::Lose`, `Op::Corrupt`), one
  marked member at a time. The oracle counts a member's mark for what it acknowledged before the
  fault (I3), and once settled every member holds every committed entry as it was committed
  (`Cluster::check_kept`); a group that does not settle is accepted only where no member's election
  the rule admits (`Cluster::electable`), or under the precedence of length (§5.2), and counted.
  Whether a group settles is judged by its progress, never a count of rounds: on ticks a group
  that moves no term, commit, applied index or last index for twice the longest timeout a member
  draws has had every member campaign with no lease left, and wins no election later.
- **Real processes.** `hyper-raft-e2e` members on hyper-log and real disks, SIGKILL at named
  durability points (a hook that stops the process at the point and the harness kills it) and at
  random, every acknowledged write recovered, F17's two cases, a failed flush injected on a device.
- **Bounds.** Each bound of §6 driven to its edge, refused with its typed error, and the thread count
  asserted constant as groups grow.

## 13. Measurement

`hyper-durable-compare` drives each project's shell and this one on the same workloads, same host,
recorded commands, load recorded (`CLAUDE.md` §1a), into `docs/benchmarks.md`:

- **mantle**: its range group on `GroupLog`, 1, 3 and 5 members, closed-loop 1 KiB entries, and
  `mantle bench log`'s 1–256 replicas; against `Replica` at origin/dev `1275bf8`.
- **focal**: `cargo bench -p focal-consensus --bench commits`'s workloads (one voter, three voters an
  entry at a time, three voters pipelined); against `DurableNode` at `7a6170e`, after F-1.
- **slates**: `publication_cost`'s workload through a RAM store; against its publication at
  `ec5e0df`.

Each reports commit latency p50, p99 and p99.9, entries a second, device flushes per committed entry,
allocations, reallocations and minor and major faults per committed entry (`hyper-measure`), context
switches, and the threads alive. The shell replaces a project's only where it is at least as fast
and allocates no more on that project's workload.

### 13.1 The log's own statistics, for an owner's metrics

`Log::stats` answers what a log measured from its opening (`LogStats`, `crates/hyper-log/src/stats.rs`):

| Field | What it counts |
|---|---|
| `frames`, `updates` | Frames written and flushed, and the updates they carried. |
| `bytes` | Bytes written: frames, persist records and confirmations, each padded to the file's alignment. |
| `flushes` | Flushes made: each unbarriered frame's, each barriered solo frame's shared frame+confirm flush, and each unbarriered confirmation written and flushed on its own. |
| `flush` | A histogram of each flush's `sync_data`, the platform's full flush (`fdatasync`, `F_FULLFSYNC`, `FlushFileBuffers`). |
| `write` | A histogram of each frame's writes, the frame and its persist record. |
| `commit_wait` | A histogram of each update's wait, from its submission to the end of the flush that let it be answered: the next frame's, whose record confirms its frame, or its frame's own confirmation's. |
| `flushing_since` | When the frame or confirmation the device holds went to it, while one does. |
| `durable_writes` | Confirmations made durable on their own without a cache flush (`pwritev2` `RWF_DSYNC` on Linux; paired `FILE_FLAG_WRITE_THROUGH` handle on Windows). |
| `durable_fallbacks` | Durable confirmation writes that fell back to a write and `sync_data()` flush (unsupported OS/file handle, or runtime `EOPNOTSUPP`, `EINVAL`, or `ENOSYS`); each also counts in `flushes`. |
| `flushed_confirmations` | Confirmations written and flushed where the file could have written them durable on their own, the device having measured the write and flush cheaper (§6.2); each also counts in `flushes`. |
| `barrier_confirmations` | Solo frames whose confirmation was ordered behind the frame and its persist record via `BlockFile::barrier_data` (`fcntl(F_BARRIERFSYNC)` on macOS regular files; barrier-capable `SimFile`) and made durable together under one `BlockFile::sync_data()` (§6.2); each counts once in `flushes`. |
| `sweeps`, `swept_bytes` | Sweeps laid (frames that copied the tail segment's live entries ahead of their updates, the log having fewer than two segments free), and the bytes of the records they relocated: what the log wrote a second time, its write amplification's own part. |
| `zeroed_bytes` | Bytes of zeros written over the slots the file grew by, ahead of their first frames while the device idled (§6.3); each also counts in `bytes`. What growing the log wrote that no record holds: on its way to the size its retention holds, as much of each slot as idle time allowed; nothing once it is there. |
| `fills`, `fill_pieces`, `fill_failures` | Slots filled ahead whole and flushed, the pieces they were written in (each no larger than the frame before it), and fills whose write or flush failed (the slot then written by its frames, nothing fenced). |
| `at` | When the owner answered. |

The thread that does a job's I/O times its writes and its flush apart and carries the times back
in the job's completion. The owner hears every completion and counts it in one allocation made at
open, and it timestamps each update at submission on the caller's thread. A reader asks the owner
through its inbox, as any query does. The owner never waits on I/O: it hands each job with the
device to another thread and goes on answering. So a flush that stalls delays no answer. It shows
as `at − flushing_since` before it ends, though the histograms hear of it only once it has. The
reader hands back the box an earlier answer gave, which is filled again, so a reader that keeps it
allocates once. A log that nobody asks pays only the counting.

**Why eight buckets a doubling.** This follows focal F26's derivation. The histogram is
`hyper_timing::Histogram` (`docs/timing.md` §2.10). A bucket's width is at most an eighth of its
least value, so a value is placed within 12.5%. The measured claims these numbers feed compare runs
that differ by 10–30%. The smallest regression worth paging on is a quarter of p99. At 12.5% a
change of 25% always lands a bucket apart, where at a factor of two (`log2` buckets) it can sit in
one. A histogram is 3,968 bytes of counts, and a log keeps three.

**No directory fence is measured.** The log writes inside one preallocated file and flushes its
directory once, at create.

## 14. Open, to be measured

1. **Depth.** The flushes a committed entry costs, and the latency, at depths 1–3 on hyper-log,
   closed and open loop: whether the third pipeline frame earns its place for one group as it does
   for the log. Measured on macOS's APFS (`benches/depth.rs`; `docs/benchmarks.md`, "A group's
   writes out, depth one to three on hyper-log"): it does not. No depth raised one group's
   throughput beyond the noise in a way that held across runs, and depth 3 raised each run's p50 by
   8–14% at light open load, where arrivals that wait for a write to finish batch into the next;
   what depth saves is a few confirmation flushes at low concurrency (5–6%), what it costs at high
   concurrency is smaller frames. On Linux, where a frame's confirmation is a durable write without
   a flush of the device's cache, and with many groups on each member's log, it does not either (the
   bench's `GROUPS`; `docs/benchmarks.md`, "A group's writes out on Linux, and many groups on their
   members' logs"): on two CI runners' disks and Docker's virtual machine on this machine a lone
   entry costs three flushes and three durable writes over the three logs where macOS's six were
   flushes; no depth beyond one raised one group's throughput outside the noise (one point fell,
   ×0.77), and depth 3 raised each run's p50 under the open loads (×1.03–1.25), outside both bands
   at 9 of 12 points. With 16 groups on each log, under the three heavier open loads depth 2 or 3
   raised each run's p50 at 14 of 18 points, outside both bands (×1.05–1.50), while the next frames
   carried their confirmations (durable writes an entry a third to two thirds of depth one's); at
   the lightest it lowered it on the runners (×0.88–0.97) and raised it in Docker (×1.40). With 256
   groups every frame is full of other groups' updates, and 4 of the 72 comparisons lie outside both
   bands. Where a flush costs nothing (the simulated device) a deeper group raised entries a second
   at 16 and 64 clients (×1.06–1.35, outside both bands at 4 of 12); on no device whose flush costs
   something did it. On macOS with many groups, where a confirmation is a full flush that the next
   frame's record saves, depth 2 never raised each run's p50 outside the noise and lowered it at 4
   of 8 open points (×0.67–0.89, the lightest loads the most), while depth 3 lowered it at the
   lighter loads (×0.64–0.71, outside both bands at 2 of 3) and raised it under the heavier ones
   with 16 groups (×1.15–1.35); no depth changed a closed loop. Open: the shell's depth on
   hyper-log, which §6 bounds at the log's three while three cost the median under load on every
   device measured, and the best depth below it differs by platform: one on Linux, where a
   confirmation is a durable write, and two on macOS, where it is a flush.
2. **Apply before local durability.** p99 commit-to-answer on a leader whose disk is the slowest of
   its quorum, with and without §4.2, on one disk per member and on a shared disk. Measured
   (`benches/apply.rs`; `docs/benchmarks.md`, "A leader applying ahead of its own write"): with the
   leader slower than its followers by a whole flush, applying ahead halves each run's median
   answer under an open load and lets one client commit 31% more entries a second; on a shared disk
   it changes nothing measurable. Its slowest entries wait to leave the leader: traced, each wait is
   a span the leader holds a `Ready` it cannot take, its three writes out, as many and as long either
   way (a flush of its disk at the median); applying ahead answers an entry once its followers hold
   it, so that wait is what is left of its tail (19–34 ms to leave against 11–28 after, its p99 lower,
   38–53 against 55–65 ms, over four runs; the 78.8 ms p99 of the first run did not come again). Open:
   a leader that sends its appends before its own write has a slot, holding the write past the
   store's depth within the core's memory bound, which would take that wait out; settled before any
   owner turns §4.2 on.
3. **The quiet commit write.** How long a volatile state machine's applied state runs ahead of its
   logged commit under focal's one-period rule, and what the write costs a quiet group. Measured
   (`benches/quiet.rs`; `docs/benchmarks.md`, "A quiet group's commit write"): one period and one
   write (29 ms at mantle's 10 ms on the disk, 121 ms at focal's 100 ms), and one write a member a
   burst, its frame and confirmation (6.1–6.9 flushes over three logs). The bench first found a quiet
   group's commit never written: no member asked to be driven at its period's end (fixed: the
   period's end is the replica's deadline, §4.1).
4. **Apply on the owner.** Apply time per `Ready` against the owner's quantum under mantle's metadata
   workload; a split only if it is exceeded. Measured (`hyper-durable-compare apply`;
   `docs/benchmarks.md`, "What applying costs the owner a drive, under mantle's metadata"): linear in
   the entries a drive applies, 0.35–1.5 µs an entry warm (7 µs for a lone entry after the disk's
   wait), 200–350 µs for a drive that applies a burst of 250, against a step quantum of 2–4 µs on
   this machine. It is exceeded whenever a drive applies more than an entry or two; the page bounds
   it, not a split: an owner sizes its page (`max_committed_size_per_ready`) from its latency budget
   and the cost an entry, where moving application off the owner would need shared ownership of the
   state machine (§7).
5. **Repair.** Bytes and time to repair a marked member by entries (R-5) against a snapshot, and the
   simulation's unavailable runs before and after R-7. Measured for R-5 (`docs/benchmarks.md`,
   "Repair by entries (R-5)"): one lost entry of 30,000 repaired in 1.8 KB and 32 µs in process
   against a snapshot's 30.7 MB and 8.9 ms; the bytes stay below the snapshot's until nearly the
   whole log is lost, and in-process time crosses near 2,000 entries. On real disks
   (`benches/repair.rs`; `docs/benchmarks.md`, "Repair by entries against an image, on the disk"):
   an image of 30–41 MB installs in 21–32 ms whatever was lost, where entries go at the member's
   replication pace, a write and a flush a window, 21–30 ms for one to ten entries and 453 ms for
   10,000. A leader should choose an image once the lost bytes at the replication rate take longer
   than the image's bytes at the path's rate and its install: from about a hundred entries in process,
   between 1,000 and 10,000 on a 1 Gb/s path. Open: the shell choosing by that rule, from the path's
   measured rate and the image's size, where today it sends entries while its log holds them. The
   bench found a core fault, fixed (hyper-raft `ORIGIN.md`, "Trusted again, what was sent while
   suspected is taken for lost"). The schedules' waits on a mark
   (`crates/hyper-raft/ORIGIN.md`, R-5 and R-7): with one marked member at a time, 97 to 192 of
   1,000 schedules a setting end waiting before R-7 and after it alike, every one inspected in a
   configuration of two voters or one; with two of three marked at once, 1,950 of 4,000 before R-7
   and 1,627 after. Open: a first lost entry's term in the mark (§5.2), and what an operator's
   rebuild of a marked member of two costs.
6. **The idle confirmation flush.** Whether hyper-log can drop the confirmation a lone frame needs
   when nothing follows it, by PAR's identifiers stored apart, or whether depth makes it rare enough
   (with depth, under load, the next frame confirms). Measured with item 1's runs: depth does not
   make it rare for one group. At depth 1 every frame paid its own confirmation flush (2.00 flushes a
   frame at every closed and open point); at depths 2 and 3 about half rode on the next frame's
   record (1.5–1.9 flushes a frame), but the deeper group wrote more, smaller frames, and its flushes
   an entry did not fall (0.97, 0.95 and 0.90 at 291 arrivals a second; 0.23, 0.23 and 0.27 at 64
   clients). Whether PAR's identifiers stored apart can drop the confirmation stays open.
7. **Budgets.** The reservation's cost per operation for an owner that passes `Unbounded`, which must
   be nothing. Measured (`benches/budget.rs`; `docs/benchmarks.md`, "What the memory budget costs an
   entry"): nothing: a build with the reservations deleted ran 0.6–0.8% more instructions an entry,
   its code's layout, not work. A budget that counts (`Bytes`) costs 13–15% more; open whether its
   settle can follow what changed instead of walking what the replica holds.
8. **slates' store.** A transition's publication cost at slates' record sizes through the shell,
   against its own path. Measured (`hyper-durable-compare publication`; `docs/benchmarks.md`,
   "slates' retention publication against a transition through the shell"): slates publishes its whole
   retained state each time, linear in its log (0.46 ms at 10,000 entries, 2.4 ms at 50,000, the BLAKE3
   hash two thirds of it); through the shell on `RamStore` a transition is 0.3 µs at every length, its
   write the update alone.

## 15. As built (D-1)

`crates/hyper-durable` (`ORIGIN.md` records where each rule came from):

- **`LogStore`** (`src/store.rs`) is not a supertrait of the core's `Storage`: the replica wraps
  the store in `Held` (`src/held.rs`), which adds what the shell keeps beside the log, the
  configuration it opened at and the snapshot it prepared, and answers the core's walks of the
  log with one entry whose buffers it reuses. A store reads as its answered writes left it, and
  adds `bounds`, `visit` (entries where the store holds them, borrowed: the state machine applies
  from the log's own buffers), `room` and `write_now` (the writes of §4.3, before the core opens).
  `GroupStore` (`src/hyperlog.rs`) is hyper-log's group handle, each write one update cut into
  frame-sized parts and answered once every part is; an owner with nothing else to do for the
  group waits on it for the oldest write's answer (`GroupStore::wait`, the log's own wait for each
  part) and drives after, as focal's `wait_persisted` does. A store pages its reads as the core
  pages (`LogStore::entries`, and `visit`'s pages): each entry counted at what it takes in a
  message (`EntryRef::encoded_bytes`), for the core takes a page its storage cut as whole.
  `GroupStore` has hyper-log count each entry at its stored bytes and the 20 its term, index and
  lengths add in a message (`hyper_log::Page`), so the log chooses the core's page before anything
  is copied; counted by the stored bytes alone, a page ran past the core's bound on an append
  (mantle, 2026-10-19: 1,553 bytes where `max_size_per_msg` was 1,024, refused by its transport on
  every retry). `RamStore` (`src/memory.rs`) completes each write as it is submitted, depth one,
  slates' case and the simplest test store.
- **A store's hold** (`src/store.rs`): `LogStore::Hold`, `held` and `release`, and
  `Fault::Held` (§2.4). hyper-log's handle, the RAM store and the tests' stores hold nothing
  (`Infallible`). `tests/shell.rs` holds a write whose entry needs a precondition until its
  owner meets it, and stops a member between the release and the write made again.
- **`StateMachine`** (`src/machine.rs`) applies an `EntryRef`, borrowed with no copy, either one
  entry at a time (`apply`) or in contiguous normal-entry batches (`apply_batch`, flushed ahead of
  any `ConfChange`, `acts_at_start` fence, or `page` byte limit via `LogStore::visit_batches`), and
  each change with the change its entry stated (its context among it); its `durable` point carries
  its term (§4.3); `image` (with the configuration held at its point, §2.3), `install` (durable
  before it returns) and `persist` are its snapshot and compaction, and `image_bytes` what its
  image would take, against which a log never compacted is weighed (§6.1).
- **`Replica`** (`src/replica.rs`): `open`, `step`, `suspect`, `trust`, `suspect_held`,
  `trust_held`, `restarted`, `set_timing`, `set_carriage` (the window a leader keeps in flight to
  a member, `docs/raft.md` §3.2, R16), `deadline`, `campaign`, `propose`, `propose_fast`, `change`,
  `catch_up` (where catching up a learner stands, for its owner to promote it, R13), `read`,
  `transfer`, `report_unreachable`, `report_snapshot`, `drive`, `compact`, `compaction_due` and
  `compactable_bytes` (the thesis's compaction rule, §6.1, R22), `hold_apply`, `apply_held`,
  `grow_members`, `set_max_size_per_msg`, `resume`, `held`, `release`; the owner's policy,
  `set_priority` and `set_inflight_bytes` (the core's, as focal's owners set them from placement
  and from what a path carries, a window stated outright where `set_carriage` derives it); what the
  owner reads to admit and account, `reads_held` (reads confirmed that wait for their apply, which
  an owner bounding reads counts beside the core's) and `budget_mut` (an owner whose budget charges
  by lane says which before a call); and on ticks (§8), `tick`, `beat`,
  `set_randomized_election_timeout`, `set_patience`; and a leader's patience with its own disk,
  the law's (§4.2): `disk_fill`, `hand_over_time` and `hand_overs_timed`, the hand-overs it began,
  `handed_over`, and `out_since`, its oldest write out, which its owner tells the node's liveness
  stream (`Driven::out_since`, `hyper_liveness::Liveness::on_pending`). While `hold_apply(true)`
  holds committed entries from `apply` / `apply_batch` / `apply_change`, ticks, votes, appends, and
  snapshot installs (`MsgSnapshot` calling `StateMachine::install`) continue, and lifting a fence
  on install preserves the owner's hold.
  `Settings::elections` is stated by every owner, with no default. Every call runs inside the unwind boundary. A drive takes the log's answers first and
  only then, applies what the fence allows, one page at most (§2.2), takes at most one `Ready`
  (§7's quantum), and writes the
  commit alone when the fence or a quiet period asks. `Settings::quiet` is the owner's period;
  an owner whose period is a measure that moves restates it as it moves (`Replica::set_quiet`, read
  back by `Replica::quiet`), as
  an event-driven owner's is the interval its liveness stream sends at.
  Elections are by suspicion (L-2, §8), or on the owner's ticks until it elects so: by suspicion, no
  ticks; a drive wakes the core and `Driven::wake` says
  when to drive again; a stalled replica's campaigns are held by the shell, a marked one's by the
  core (§5.1).
- **`Owner`** (`src/owner.rs`): an arena by generational handle, one waker a slot made by the
  embedder, turns by deficit round robin with a quantum of one `Ready`. The crate spawns nothing.
- **`Budget`**: reserved before an input, settled to the replica's resident bytes after each call;
  `Unbounded` compiles both out. Its `room`, the free bytes of the group's own allowance (`None`
  unbounded), is what a leader's patience in the disk mode weighs its backlog against (§4.2); a
  reservation it refuses is asked again once the core gave back its spare room (`Raft::trim`), and
  an answer to what the member asked is taken whatever the room (§4.2, "A full budget still
  drains").

What waits on core steps not built:

- **R-5** (built, §5.1): a marked member's repair is the core's, by entries; the shell's snapshot
  request and its serving are gone.
- **R-7** (built, §5.2): a marked member campaigns on its log, without its own vote, where the
  others can be a quorum; the shell holds only a stalled member's campaigns.
- **Asked of the core besides:** `RawNode::into_store`, so a closed replica gives back its store;
  and the fast track's proposals not yet durable, so a refused write that held them is made again
  instead of fencing the replica. No owner of the three projects enables the fast track yet;
  `hyper-durable-e2e` runs it (`--fast`, the `fast-kill-*` scenarios, `docs/sim.md` §15.13).

hyper-log changed with it (`crates/hyper-durable/ORIGIN.md`): writes sent behind a refused one are
refused (`LogError::Behind`), and `GroupLog::depth` and `has_room`. `GROUP_SUBMISSIONS` is still two,
not `PIPELINE_FRAMES` plus one (§11): at four, a group of frame-sized writes holds all three frames'
bytes and a cold group's room goes; a group's third write waits in the log for its own room, which
§14 item 1 measures.

Tests (`crates/hyper-durable/tests`):

- `sim.rs`: five shapes (three voters at depth three with a durable state machine; at depth two
  with a replayed one; a control group, every entry acted on at start; a leader applying before its
  write is durable, its disk the slowest; five voters at depth one), 128 seeds of 5,000 steps each
  by default, with refusals, failed writes, crashes, compactions and changes, and after every step
  the compaction rule's count of each live member against a walk of its log (§6.1); and a crash after
  every step of a schedule that did something, in turn (`a_crash_after_every_durability_event_loses_nothing_durable`).
  Members elect by suspicion: a tenth of the steps are a detector's word about a peer (right nine
  in ten of a member that is down, wrong one in ten of one that is up), the clock moves a
  millisecond a step, a member reopened after a crash is told to the others as restarted, and the
  group settles with every detector trusting every member. The round tail and the span are half a
  second each, as the ticks before waited ten ticks of fifty steps and drew over ten more. Soaked
  by suspicion at 1,000 seeds a shape and the crash after every event at 64 seeds; the soak found
  one harness defect, a settle that resumed a stalled replica once and never again while a refusal
  taken after it stalled the replica anew (seed 5, crash 4), now resumed each round.
  A crash after a drive is the harder case for every event inside it: nothing durable changes
  within a drive, and what it released has left. Soaked at 1,000 seeds a shape; three shell
  defects were found and fixed so (a commit-only write naming entries not yet written; a
  compaction behind a snapshot's start still out; a refused write made again before room was
  freed, a refusal a drive), and one in the harness's own model of hyper-log's refusals. At 1,000
  seeds a shape on R-3's core, one more (seed 600 of five voters at depth one): a refused write
  made again with a snapshot the core took while it was out, which no `Ready` had given, started
  the log past the state machine (I8), so that a member stopped there would not open; fixed in
  `make_again`, test `a_write_made_again_never_starts_the_log_past_the_state_machine`. It is in
  `main`'s shell; R-3's out-of-order acknowledgement (R17) changed the schedules that reach it.
  With the compaction rule's count checked at every step (R22), soaked again at 1,000 seeds a
  shape and the crash after every event at 64 seeds. At 10,000 seeds a shape on R-8's core, one
  more (seed 9785 of the leader applying ahead): a refused write made again held the entries no
  `Ready` had issued as well as the refused ones, under a notice that covers only the refused
  ones, so the core issued those entries again; the store, already holding them, let a
  compaction made while that second write stalled pass them, and refused the write made again
  below its start. It is in `main`'s shell (the test fails there); R-8 changed the schedules that
  reach it. Fixed in `make_again`, test `a_write_made_again_holds_only_what_the_refused_writes_held`;
  soaked at 10,000 seeds a shape.
- `directed.rs`: mantle's four cases and focal's two, on hyper-log over simulated devices with the
  power cut at each write and flush in turn, both ways of taking readies. The founder campaigns on
  its owner's word; the members are given their timing once it leads, as no span is chosen before
  their paths are measured, and a member whose power was cut reopens timed, told to the others as
  restarted.
- `crates/hyper-durable-e2e`, real processes: each member a `Replica` on hyper-log over a real,
  fully flushed file (`DeviceFile`), over UDP in hyper-raft-e2e's datagrams, woken by its log's
  answers through a datagram to its own socket (five threads a process, whatever it holds, with the
  one that watches for its test to go). The members elect by suspicion on their own detectors:
  each runs the node-pair liveness stream, its heartbeats proved by its replica's writes or, idle,
  by an empty update of a group of the stream's own on the same log, in a run it keeps beside its
  log and raises at each start (`hyper_raft_e2e::run`, a record kept whole), and takes the stream's changes
  to its replica and its group's timing from what the stream measured, as `Owner` does
  (`docs/timing.md` §2.9, "On real detectors"). The test tells no member what to believe and
  derives nothing: it waits on facts while the group moves, for a quiet period of the members'
  own law, quiet only while the test hears every member, by hyper-raft-e2e's rule
  (`hyper_raft_e2e::quiet`): a look that did not hear a member decides nothing; the time a member
  had a write of its log out extends the wait, for the log's threads make its writes and its group
  moves through it only as they become durable; and a member silent, or heard with its oldest write
  out, past the longest one write any member has reported (or the hold the test ordered) and the
  quiet period, each counted less the timeout a look waits for its answer, fails the wait, named
  (`docs/timing.md` §2.9, "The same rule in the other harnesses"). The test (`tests/kill.rs`) kills the leader and a follower with `SIGKILL` at each named durability
  point (a write submitted; a write durable whose answer was not taken; messages released), and at
  seeded random points and counts; focal's F17 cases (the founder killed once it applied the
  removal of its only peer, the peer stopped for good, elects itself alone; killed with the removal
  behind its fence, the group finishes it; a host that acted on a fence, restarted told of no one,
  acts on it again from its own log); a failed flush, after which the member fences, exits
  and rejoins; a stalled disk, whose member every other suspects and the group elects without;
  the survivors of a stalled leader electing while their devices hold every flush past a quiet
  period (the fault file's hold); and a member stopped, which the wait for what it cannot do names
  before it lets it go.
  At every restart, every member that heard the last run reports the restart its stream saw. Every answered write reads back linearizably and every member applies the same
  history. With the fence taken out the fence host reopens below the fence it acted on; the
  founder's window is too narrow between processes to fail there (its write is on its way when it
  applies), which `directed.rs` covers deterministically.
- Measured against mantle's shell (`crates/hyper-durable-compare`, `docs/benchmarks.md`, "The
  durable shell against mantle's", "The three losses ... traced" and "mantle's range replica on the
  shell (D-1)"): faster with three and five members and 18–36% fewer allocations. Of the losses:
  - the reallocations were the core's unstable log and outgoing queue giving up their capacity
    when readies are taken ahead, and the member keeping one spare queue while three writes out
    each held one; the core keeps its capacity and a spare for each ready in flight, and the
    driving thread reallocates as mantle's shell does once a group has warmed;
  - the extra switches are involuntary, the price of the overlap, for the same CPU time; per
    entry they are within a few percent of mantle's either way;
  - the one-member tail is the device's: an entry's latency is its write's and the same few tens
    of microseconds on both shells.
- **mantle (D-1), switched** (mantle branch `shared-d1`, 2026-10-03): its range replica is this
  shell with its engine and layer as `RangeMachine`, `durable` the engine's durable index with
  the term the engine keeps beside it, its applied answers one record a command; elections on
  ticks, no quiet write. Measured on its workload, it commits a group of three or five at a median
  39–44% lower than mantle's shell on real files, with 30–43% fewer allocations and the same
  reallocations, and one member evenly (`docs/benchmarks.md`, "mantle's range replica on the
  shell (D-1)"). The move found two core faults, fixed: a campaign's vote requests left waiting
  through many timeouts (`ORIGIN.md`, "A campaign supersedes the requests still waiting"), and
  the one spare queue (`ORIGIN.md`, "A spare queue for each ready in flight").
- `liveness.rs`: the shell on the node-pair liveness stream (L-3), three nodes on one simulated
  clock, 64 seeds by default: elected from nothing, silent while idle but after a detector's change,
  and the leader's node killed, suspected by every survivor within its stated bound and replaced
  (`docs/timing.md` §2.9).
- `shell.rs`, `hyperlog.rs`, `threads.rs`: each bound of §6 at its edge, the open repairs of §4.3,
  marks (a marked member of three campaigning on its log, one of two asking no one), the unwind
  boundary, the owner's turns, parts and refusals on hyper-log, and the threads
  an owner's sixty-four groups cost (none of their own).
- `hardening_sim.rs`: deterministic `twice()` `hyper-sim` VOPR suite covering 2-data-voter +
  1-`Witness` crash failover without electing or applying on `Witness`, `QuorumGuard` /
  `EvictionLimiter` partition freeze and `3 -> 2` even-cliff rejection vs `3 -> 4 -> 3`,
  `FlappingDetector` churn telemetry without blocking elections, and `hyper-log` D1 double-read /
  verified-frame single-group quarantine.

### 15.1 Hardening primitives, Witness shell and quiet-reopen snapshot serving

- **Quiet-reopen snapshot serving (`src/replica.rs`):** under lazy reopen imaging (no eager
  snapshot pinned at `Replica::open`), `Replica::drive` (`prepare_asked`, guarded by
  `self.stall.is_none()` so stalled replicas emit no Raft messages) and `Kind::Start` compaction
  completion immediately serve `MsgSnapshot` to waiting peers matching either an explicit
  `pending_request_snapshot != 0 && pending_request_snapshot <= offered` or a lagging peer with
  `pending_request_snapshot == 0 && next_index <= start`, requiring zero post-reopen proposals or
  ticks (`tests/shell.rs`).
- **`Witness` shell integration (`Replica::{is_witness, is_peer_witness, set_witness,
  set_peer_witness}`, `StateMachine::install_configuration`):** mirrors `Config::witness` and peer
  witness marks (`docs/raft.md` §3.8), persists full Raft WAL entries and advances `applied()`,
  skips `StateMachine::apply` on all normal entries, and never calls `StateMachine::image` or
  retains user-state snapshots. Before advancing a witness's WAL start (either on `MsgSnapshot`
  install or via `Replica::compact`), the shell persists `(point, configuration)` through the
  defaulted `StateMachine::install_configuration` method (which fails closed by default so a
  witness never silently loses membership state), allowing `Replica::compact` to advance a
  witness's WAL start and drain `compactable_bytes()` / `sizes` while upholding I8 (`repair_at_open`
  runs uniformly for witnesses and data voters so reopen always restores the exact durable
  `ConfState`). Witness replicas also refuse client `propose`, `propose_batch`, `propose_fast`
  and `change` calls cleanly with `ReplicaError::Refused(hyper_raft::Error::NotPromotable)` before
  touching the memory budget.
- **Zero-allocation batching and closed-loop buffer reuse (`Replica::{propose_batch,
  recycle_messages}`, `GroupLog::{take_entry_buf, shrink_spares}`, `LogStore::shrink_spares`,
  `encode_entry_into`):** `propose`, `propose_batch` and `propose_fast` reserve checked byte
  budgets including `entries.len() * size_of::<Entry>()` and `context.len().max(context.capacity())`
  + `data.len().max(data.capacity())`, returning `ReplicaError::Budget(u64::MAX)` on overflow;
  `Replica::write_ready` borrows `&[Entry]` directly from `RawNode::ready_in_place`; `GroupStore`
  reuses cleared entry buffers pooled by `Mirror` eviction (`SpareEntries`, bounded by `group_cache`
  / `frame_room` with a 2× `take_entry_buf` slack guard and exact-fit `decode_page`); and
  `Replica::reserve` invokes `LogStore::shrink_spares()` alongside `Raft::trim()` whenever the
  memory budget is tight.
- **Partition-safe eviction and quorum-cliff guard (`src/quorum_guard.rs`):** pure sans-io,
  zero-allocation `EvictionLimiter` (`EvictionBudget::from_span`,
  `EvictionDecision::{Allow, FrozenSystemic, FrozenBudget}`, scaled GCRA rate limiting and
  `systemic_threshold` freezing mass automated eviction when `>= floor((n − 1)/2)` voters — `2`
  for 3–4 voters, `1` for `<= 2` — or `systemic_peers` go suspect concurrently) paired with
  `QuorumGuard` (`ShrinkDecision::{Allow, EvenQuorumCliff}`, `check_shrink`, `check_plan`).
- **Shared-WAL D1 recovery hardening in `hyper-log` (`crates/hyper-log/src/{format,recover,device,owner/write,writer,lib}.rs`):**
  - *Uncached tail double-read:* before erasing a failing unconfirmed tail frame, recovery performs
    a second independent direct `BlockFile::read_exact_at` bypassing `Reader`'s RAM window; a
    transient read glitch that verifies cleanly on re-read is accepted (`transient_reads += 1`)
    without erasing valid tail bytes, while persistent torn tails fail both reads and are erased.
  - *Fail-closed opt-in `Log::open_quarantining` (`try_open_quarantining`, `open_quarantining_with`,
    `QuarantineRecovery`, `QuarantinedGroup`):* leaves `Log::open -> Recovery` unchanged. Any
    mid-file outer frame-CRC or sealed-log MAC failure strictly fails closed (`LogError::Damaged` /
    `LogError::Tampered`) so sibling Raft votes (`HardState`) can never be dropped silently.
    Single-group quarantine applies only inside frames whose outer header and CRC/MAC verified
    cleanly, using `format::records_quarantining_in_order` (with `format::records_quarantining` as
    the public companion) to isolate an inner `entry_crc`-failed group into `recovery.damaged` +
    `quarantined` while preserving all sibling groups intact. Replay clears prior quarantine for a
    group when `Owned::Removed` is replayed (in exact inter- and intra-frame record order) so a
    quarantined -> removed -> rebuilt group survives reopen and removed groups are never
    resurrected as `Damaged`. Tail sweeps apply the same segment-wide replay-order `Owned::Removed`
    clearing and validate both zero remaining active-corrupt live groups and exact live-piece count
    completeness strictly before laying out or flushing any tail-advancing frame.


