/-!
# Formal Verification of ICE Pacing, Triggered-Queue Bounds & Restart Generation Isolation (`rtci-ice`)

Machine-checked Lean 4 proofs (zero `sorry`, zero custom axioms) of the RFC 8445 ICE
connectivity-check pacing, bounded triggered-check queue, finite checklist termination,
and ICE-restart generation isolation invariants in `rtci-ice/src/agent/`:

1. **Bounded Triggered-Check Queue (`triggered_queue_bounded`)**:
   - Enqueuing triggered checks (and any arbitrary trace of enqueue/dequeue/clear operations)
     NEVER exceeds `maxTriggered`.
2. **Checklist Finite Termination (`checklist_finite_termination`)**:
   - Every candidate pair transitions through `Frozen → Waiting → InProgress → {Succeeded, Failed}`
     with bounded retries `maxRetries`.
   - Under a strictly decreasing ordinal measure (`pairMeasure` / `checklistMeasure`), every
     pair and the entire checklist ALWAYS reach an absorbing terminal state (`Succeeded` or
     `Failed`) in finitely many progress steps (at most `checklistMeasure` steps).
3. **ICE Restart Generation Isolation (`restart_generation_isolated`)**:
   - After `iceRestart` increments `activeGeneration`, candidate pairs from ANY stale
     generation (`pair.generation < activeGeneration`) can NEVER be nominated as the active
     selected pair — both immediately and across any subsequent trace of ICE operations.
4. **RFC 8445 §14.2 Connectivity-Check Ta Pacing (`pacing_enforces_ta_interval`)**:
   - Outbound connectivity checks are strictly spaced by at least `taMs` milliseconds.
-/

namespace RtciFormal.IcePacing

/-! ## 1. Candidate-Pair Check State & Bounded Triggered-Check Queue -/

abbrev PairId := Nat

inductive CheckState where
  | frozen
  | waiting
  | inProgress
  | succeeded
  | failed
  deriving DecidableEq, Repr

def CheckState.isTerminal : CheckState → Bool
  | .succeeded => true
  | .failed    => true
  | _          => false

structure CandidatePair where
  pairId     : PairId
  generation : Nat
  state      : CheckState
  retries    : Nat
  maxRetries : Nat
  deriving DecidableEq, Repr

/-- Bounded triggered-check queue (RFC 8445 §7.3.1.4). -/
structure TriggeredQueue where
  maxTriggered : Nat
  entries      : List PairId
  deriving DecidableEq, Repr

def TriggeredQueue.empty (maxTriggered : Nat) : TriggeredQueue :=
  { maxTriggered, entries := [] }

/-- Enqueues `pairId` onto the triggered-check queue iff `entries.length < maxTriggered`
    and `pairId` is not already queued. -/
def TriggeredQueue.enqueue (q : TriggeredQueue) (pairId : PairId) : TriggeredQueue :=
  if q.entries.length < q.maxTriggered && !q.entries.any (fun p => p == pairId) then
    { q with entries := q.entries ++ [pairId] }
  else
    q

/-- Dequeues the head triggered check (FIFO), if any. -/
def TriggeredQueue.dequeue (q : TriggeredQueue) : TriggeredQueue × Option PairId :=
  match q.entries with
  | []       => (q, none)
  | hd :: tl => ({ q with entries := tl }, some hd)

inductive QueueOp where
  | enqueue (pairId : PairId)
  | dequeue
  | clear
  deriving DecidableEq, Repr

def TriggeredQueue.step (q : TriggeredQueue) : QueueOp → TriggeredQueue
  | .enqueue p => q.enqueue p
  | .dequeue   => (q.dequeue).1
  | .clear     => { q with entries := [] }

def TriggeredQueue.runTrace (q : TriggeredQueue) : List QueueOp → TriggeredQueue
  | []         => q
  | op :: rest => (q.step op).runTrace rest

/-- **Headline Theorem 1 (`triggered_queue_bounded`)**:
    1. A single `enqueue` preserves `q.entries.length ≤ q.maxTriggered`.
    2. ANY arbitrary trace of `enqueue`, `dequeue`, and `clear` operations preserves
       `entries.length ≤ maxTriggered`. -/
theorem triggered_queue_bounded (q : TriggeredQueue) (hbound : q.entries.length ≤ q.maxTriggered) :
    (∀ p, (q.enqueue p).entries.length ≤ q.maxTriggered) ∧
    (∀ ops : List QueueOp, (q.runTrace ops).entries.length ≤ q.maxTriggered) := by
  have henq : ∀ (q0 : TriggeredQueue), q0.entries.length ≤ q0.maxTriggered →
      ∀ p, (q0.enqueue p).entries.length ≤ q0.maxTriggered := by
    intro q0 hb p
    unfold TriggeredQueue.enqueue
    by_cases hc : (q0.entries.length < q0.maxTriggered && !q0.entries.any (fun x => x == p)) = true
    · simp only [hc, ↓reduceIte, List.length_append, List.length_singleton]
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hc
      omega
    · simp only [hc, Bool.false_eq_true, ↓reduceIte]
      exact hb
  have hstep : ∀ (q0 : TriggeredQueue) (op : QueueOp),
      q0.entries.length ≤ q0.maxTriggered →
      (q0.step op).entries.length ≤ q0.maxTriggered ∧
      (q0.step op).maxTriggered = q0.maxTriggered := by
    intro q0 op hb
    cases op with
    | enqueue p =>
        refine ⟨henq q0 hb p, ?_⟩
        simp only [TriggeredQueue.step, TriggeredQueue.enqueue]
        split <;> rfl
    | dequeue =>
        simp only [TriggeredQueue.step, TriggeredQueue.dequeue]
        cases h : q0.entries with
        | nil =>
            simp [h]
        | cons hd tl =>
            simp only [h, List.length_cons] at hb
            simp only [h]
            exact ⟨by omega, trivial⟩
    | clear =>
        exact ⟨Nat.zero_le _, rfl⟩
  refine ⟨henq q hbound, ?_⟩
  intro ops
  suffices ∀ (q0 : TriggeredQueue) (l : List QueueOp),
      q0.entries.length ≤ q0.maxTriggered →
      (q0.runTrace l).entries.length ≤ q0.maxTriggered by
    exact this q ops hbound
  intro q0 l
  induction l generalizing q0 with
  | nil => intro hb; exact hb
  | cons op rest ih =>
      intro hb
      rcases hstep q0 op hb with ⟨hb', hmax'⟩
      have hrec := ih (q0.step op) (by rw [hmax']; exact hb')
      rw [hmax'] at hrec
      exact hrec

/-! ## 2. Candidate-Pair & Checklist Finite Termination -/

/-- Progress events that advance a single non-terminal candidate pair toward completion. -/
inductive PairProgressEvent where
  | unfreeze
  | startCheck
  | checkSucceeded
  | checkTimeout
  deriving DecidableEq, Repr

/-- Deterministic progress transition for one candidate pair.
    Both `succeeded` and `failed` are absorbing states. -/
def CandidatePair.progressStep (p : CandidatePair) (ev : PairProgressEvent) : CandidatePair :=
  match p.state, ev with
  | .frozen, .unfreeze         => { p with state := .waiting }
  | .waiting, .startCheck      => { p with state := .inProgress }
  | .inProgress, .checkSucceeded => { p with state := .succeeded }
  | .inProgress, .checkTimeout =>
      if p.retries < p.maxRetries then
        { p with retries := p.retries + 1 }
      else
        { p with state := .failed }
  | _, _ => p

/-- Canonical next progress step when a pair is driven by the scheduler (given a boolean
    oracle `succeeded` for whether the current in-progress check receives a valid response). -/
def CandidatePair.driveOnce (p : CandidatePair) (succeeded : Bool) : CandidatePair :=
  match p.state with
  | .frozen     => p.progressStep .unfreeze
  | .waiting    => p.progressStep .startCheck
  | .inProgress =>
      if succeeded then p.progressStep .checkSucceeded
      else p.progressStep .checkTimeout
  | .succeeded  => p
  | .failed     => p

/-- Runs a sequence of per-step response outcomes on a candidate pair. -/
def CandidatePair.driveTrace (p : CandidatePair) : List Bool → CandidatePair
  | [] => p
  | ok :: rest => (p.driveOnce ok).driveTrace rest

/-- Strictly decreasing termination measure for a single candidate pair. -/
def CandidatePair.measure (p : CandidatePair) : Nat :=
  match p.state with
  | .succeeded  => 0
  | .failed     => 0
  | .inProgress => (p.maxRetries - p.retries) + 1
  | .waiting    => (p.maxRetries - p.retries) + 2
  | .frozen     => (p.maxRetries - p.retries) + 3

theorem CandidatePair.measure_zero_iff_terminal (p : CandidatePair) :
    p.measure = 0 ↔ p.state.isTerminal = true := by
  cases h : p.state <;> simp [CandidatePair.measure, CheckState.isTerminal, h]

/-- Both `succeeded` and `failed` are strictly absorbing under all progress events. -/
theorem CandidatePair.terminal_absorbing (p : CandidatePair) (hterm : p.state.isTerminal = true)
    (ev : PairProgressEvent) :
    p.progressStep ev = p := by
  cases h : p.state <;> simp [CheckState.isTerminal, h] at hterm
  · cases ev <;> simp [CandidatePair.progressStep, h]
  · cases ev <;> simp [CandidatePair.progressStep, h]

theorem CandidatePair.driveOnce_strictly_decreases_measure (p : CandidatePair)
    (hnonterm : p.state.isTerminal = false) (ok : Bool) :
    (p.driveOnce ok).measure < p.measure := by
  cases h : p.state <;> simp [CheckState.isTerminal, h] at hnonterm
  · simp [CandidatePair.driveOnce, CandidatePair.progressStep, CandidatePair.measure, h]
  · simp [CandidatePair.driveOnce, CandidatePair.progressStep, CandidatePair.measure, h]
  · unfold CandidatePair.driveOnce CandidatePair.progressStep CandidatePair.measure
    simp only [h]
    cases ok
    · by_cases hlt : p.retries < p.maxRetries
      · simp [hlt]; omega
      · simp [hlt]
    · simp

private theorem CandidatePair.driveTrace_terminal_stays (p : CandidatePair)
    (hterm : p.state.isTerminal = true) (outcomes : List Bool) :
    (p.driveTrace outcomes).state.isTerminal = true := by
  induction outcomes generalizing p with
  | nil => exact hterm
  | cons ok rest ih =>
      have hsame : p.driveOnce ok = p := by
        cases h : p.state <;> simp [CheckState.isTerminal, h] at hterm
        · simp [CandidatePair.driveOnce, h]
        · simp [CandidatePair.driveOnce, h]
      rw [CandidatePair.driveTrace, hsame]
      exact ih p hterm

private theorem CandidatePair.driveTrace_reaches_terminal (p : CandidatePair)
    (outcomes : List Bool) (hlen : p.measure ≤ outcomes.length) :
    (p.driveTrace outcomes).state.isTerminal = true := by
  induction outcomes generalizing p with
  | nil =>
      simp only [List.length_nil, Nat.le_zero] at hlen
      exact (CandidatePair.measure_zero_iff_terminal p).mp hlen
  | cons ok rest ih =>
      simp only [CandidatePair.driveTrace, List.length_cons] at hlen ⊢
      cases ht : p.state.isTerminal with
      | true =>
          have hsame : p.driveOnce ok = p := by
            cases h : p.state <;> simp [CheckState.isTerminal, h] at ht
            · simp [CandidatePair.driveOnce, h]
            · simp [CandidatePair.driveOnce, h]
          rw [hsame]
          exact CandidatePair.driveTrace_terminal_stays p ht rest
      | false =>
          have hdec := CandidatePair.driveOnce_strictly_decreases_measure p ht ok
          exact ih (p.driveOnce ok) (by omega)

/-- Total checklist termination measure: sum of `CandidatePair.measure` over all pairs. -/
def checklistMeasure : List CandidatePair → Nat
  | []      => 0
  | p :: ps => p.measure + checklistMeasure ps

/-- Drives the first non-terminal pair in the checklist one step forward. -/
def driveChecklistOnce (ok : Bool) : List CandidatePair → List CandidatePair
  | [] => []
  | p :: ps =>
      if p.state.isTerminal then
        p :: driveChecklistOnce ok ps
      else
        p.driveOnce ok :: ps

/-- Drives a checklist through a list of per-tick network response outcomes. -/
def driveChecklist (pairs : List CandidatePair) : List Bool → List CandidatePair
  | []         => pairs
  | ok :: rest => driveChecklist (driveChecklistOnce ok pairs) rest

private theorem checklistMeasure_zero_iff_all_terminal (pairs : List CandidatePair) :
    checklistMeasure pairs = 0 ↔ ∀ p ∈ pairs, p.state.isTerminal = true := by
  induction pairs with
  | nil =>
      simp [checklistMeasure]
  | cons p ps ih =>
      simp only [checklistMeasure, Nat.add_eq_zero_iff, CandidatePair.measure_zero_iff_terminal,
        ih, List.mem_cons, forall_eq_or_imp]

private theorem driveChecklistOnce_decreases_measure (pairs : List CandidatePair) (ok : Bool)
    (hpos : 0 < checklistMeasure pairs) :
    checklistMeasure (driveChecklistOnce ok pairs) < checklistMeasure pairs := by
  induction pairs with
  | nil =>
      simp [checklistMeasure] at hpos
  | cons p ps ih =>
      unfold driveChecklistOnce
      cases ht : p.state.isTerminal with
      | true =>
          have hp0 : p.measure = 0 := (CandidatePair.measure_zero_iff_terminal p).mpr ht
          simp only [ht, ↓reduceIte, checklistMeasure, hp0, Nat.zero_add] at hpos ⊢
          exact ih hpos
      | false =>
          simp only [Bool.false_eq_true, ↓reduceIte, checklistMeasure]
          have hdec := CandidatePair.driveOnce_strictly_decreases_measure p ht ok
          omega

private theorem driveChecklistOnce_zero_preserves (pairs : List CandidatePair) (ok : Bool)
    (hzero : checklistMeasure pairs = 0) :
    checklistMeasure (driveChecklistOnce ok pairs) = 0 := by
  induction pairs with
  | nil => rfl
  | cons p ps ih =>
      simp only [checklistMeasure, Nat.add_eq_zero_iff] at hzero
      have ht : p.state.isTerminal = true :=
        (CandidatePair.measure_zero_iff_terminal p).mp hzero.1
      simp only [driveChecklistOnce, ht, ↓reduceIte, checklistMeasure, hzero.1, Nat.zero_add]
      exact ih hzero.2

/-- **Headline Theorem 2 (`checklist_finite_termination`)**:
    Under finite retries per candidate pair:
    1. Every single pair driven for at least `p.maxRetries + 3` steps ALWAYS reaches an
       absorbing terminal state (`Succeeded` or `Failed`).
    2. An entire checklist driven for at least `checklistMeasure pairs` ticks ALWAYS reaches
       the all-terminal state (`∀ p ∈ final, p.state = .succeeded ∨ p.state = .failed`). -/
theorem checklist_finite_termination :
    (∀ (p : CandidatePair) (outcomes : List Bool),
      p.maxRetries + 3 ≤ outcomes.length →
      (p.driveTrace outcomes).state = .succeeded ∨
      (p.driveTrace outcomes).state = .failed) ∧
    (∀ (pairs : List CandidatePair) (outcomes : List Bool),
      checklistMeasure pairs ≤ outcomes.length →
      ∀ p ∈ driveChecklist pairs outcomes,
        p.state = .succeeded ∨ p.state = .failed) := by
  constructor
  · intro p outcomes hlen
    have hmeas : p.measure ≤ outcomes.length := by
      cases h : p.state <;> simp [CandidatePair.measure, h] <;> omega
    have hterm := CandidatePair.driveTrace_reaches_terminal p outcomes hmeas
    cases hs : (p.driveTrace outcomes).state <;> simp [CheckState.isTerminal, hs] at hterm ⊢
  · intro pairs outcomes hlen
    have hall : checklistMeasure (driveChecklist pairs outcomes) = 0 := by
      induction outcomes generalizing pairs with
      | nil =>
          simp only [List.length_nil, Nat.le_zero] at hlen
          exact hlen
      | cons ok rest ih =>
          simp only [driveChecklist, List.length_cons] at hlen ⊢
          by_cases h0 : checklistMeasure pairs = 0
          · have h0' := driveChecklistOnce_zero_preserves pairs ok h0
            exact ih (driveChecklistOnce ok pairs) (by omega)
          · have hdec := driveChecklistOnce_decreases_measure pairs ok (by omega)
            exact ih (driveChecklistOnce ok pairs) (by omega)
    intro p hp
    have hterm := (checklistMeasure_zero_iff_all_terminal _).mp hall p hp
    cases hs : p.state <;> simp [CheckState.isTerminal, hs] at hterm ⊢

/-! ## 3. Multi-Generation ICE Restart Isolation & Ta Pacing -/

/-- ICE agent checklist + pacing + generation state. -/
structure IcePacingState where
  activeGeneration : Nat
  pairs            : List CandidatePair
  triggered        : TriggeredQueue
  selectedPair     : Option CandidatePair
  lastCheckMs      : Nat
  taMs             : Nat
  hasSentCheck     : Bool
  deriving DecidableEq, Repr

def IcePacingState.init (maxTriggered taMs : Nat) : IcePacingState :=
  { activeGeneration := 0
    pairs := []
    triggered := TriggeredQueue.empty maxTriggered
    selectedPair := none
    lastCheckMs := 0
    taMs := taMs
    hasSentCheck := false }

/-- Well-formedness invariant:
    1. Triggered queue never exceeds `maxTriggered`.
    2. Any nominated `selectedPair` belongs to the CURRENT `activeGeneration` and has
       `state = .succeeded`. -/
def IcePacingState.WF (st : IcePacingState) : Prop :=
  st.triggered.entries.length ≤ st.triggered.maxTriggered ∧
  ∀ p, st.selectedPair = some p → p.generation = st.activeGeneration ∧ p.state = .succeeded

theorem IcePacingState.wf_init (maxTriggered taMs : Nat) :
    (IcePacingState.init maxTriggered taMs).WF := by
  refine ⟨Nat.zero_le _, ?_⟩
  intro p hp; cases hp

/-- Performs an RFC 8445 §9.1.1 ICE restart: increments `activeGeneration`, clears any
    previously selected pair, and purges stale triggered checks. -/
def IcePacingState.iceRestart (st : IcePacingState) : IcePacingState :=
  { st with
      activeGeneration := st.activeGeneration + 1
      selectedPair := none
      triggered := { st.triggered with entries := [] } }

/-- Nominates candidate pair `p` iff it belongs to `activeGeneration` and has `Succeeded`. -/
def IcePacingState.nominatePair (st : IcePacingState) (p : CandidatePair) : IcePacingState :=
  if p.generation == st.activeGeneration && p.state == .succeeded then
    { st with selectedPair := some p }
  else
    st

/-- Enqueues a triggered check in `st`. -/
def IcePacingState.enqueueTriggered (st : IcePacingState) (pid : PairId) : IcePacingState :=
  { st with triggered := st.triggered.enqueue pid }

/-- Sends one paced connectivity check at `nowMs` iff `Ta` spacing is respected. -/
def IcePacingState.sendPacedCheck (st : IcePacingState) (nowMs : Nat) :
    IcePacingState × Bool :=
  if !st.hasSentCheck || st.lastCheckMs + st.taMs ≤ nowMs then
    ({ st with lastCheckMs := nowMs, hasSentCheck := true }, true)
  else
    (st, false)

inductive IceOp where
  | enqueueTriggered (pid : PairId)
  | nominate (pair : CandidatePair)
  | iceRestart
  | sendPacedCheck (nowMs : Nat)
  deriving DecidableEq, Repr

def IcePacingState.step (st : IcePacingState) : IceOp → IcePacingState
  | .enqueueTriggered pid => st.enqueueTriggered pid
  | .nominate p           => st.nominatePair p
  | .iceRestart           => st.iceRestart
  | .sendPacedCheck t     => (st.sendPacedCheck t).1

def IcePacingState.runOps (st : IcePacingState) : List IceOp → IcePacingState
  | []         => st
  | op :: rest => (st.step op).runOps rest

private theorem IcePacingState.wf_step (st : IcePacingState) (hwf : st.WF) (op : IceOp) :
    (st.step op).WF := by
  cases op with
  | enqueueTriggered pid =>
      simp only [IcePacingState.step, IcePacingState.enqueueTriggered]
      have hmax : (st.triggered.enqueue pid).maxTriggered = st.triggered.maxTriggered := by
        unfold TriggeredQueue.enqueue; split <;> rfl
      refine ⟨?_, hwf.2⟩
      rw [hmax]
      exact (triggered_queue_bounded st.triggered hwf.1).1 pid
  | nominate p =>
      simp only [IcePacingState.step, IcePacingState.nominatePair]
      by_cases hc : (p.generation == st.activeGeneration && p.state == .succeeded) = true
      · simp only [hc, ↓reduceIte]
        simp only [Bool.and_eq_true, beq_iff_eq] at hc
        refine ⟨hwf.1, ?_⟩
        intro q hq
        simp only [Option.some.injEq] at hq
        rw [← hq]
        exact hc
      · simp only [hc, Bool.false_eq_true, ↓reduceIte]
        exact hwf
  | iceRestart =>
      refine ⟨Nat.zero_le _, ?_⟩
      intro p hp; cases hp
  | sendPacedCheck t =>
      simp only [IcePacingState.step, IcePacingState.sendPacedCheck]
      split
      · exact hwf
      · exact hwf

private theorem IcePacingState.gen_monotonic_step (st : IcePacingState) (op : IceOp) :
    st.activeGeneration ≤ (st.step op).activeGeneration := by
  cases op with
  | enqueueTriggered _ => exact Nat.le_refl _
  | nominate _ =>
      simp only [IcePacingState.step, IcePacingState.nominatePair]
      split <;> exact Nat.le_refl _
  | iceRestart =>
      simp only [IcePacingState.step, IcePacingState.iceRestart]
      omega
  | sendPacedCheck _ =>
      simp only [IcePacingState.step, IcePacingState.sendPacedCheck]
      split <;> exact Nat.le_refl _

private theorem IcePacingState.wf_and_gen_runOps (st : IcePacingState) (hwf : st.WF)
    (ops : List IceOp) :
    (st.runOps ops).WF ∧ st.activeGeneration ≤ (st.runOps ops).activeGeneration := by
  induction ops generalizing st with
  | nil => exact ⟨hwf, Nat.le_refl _⟩
  | cons op rest ih =>
      have hwf1 := IcePacingState.wf_step st hwf op
      have hgen1 := IcePacingState.gen_monotonic_step st op
      rcases ih (st.step op) hwf1 with ⟨hwf2, hgen2⟩
      exact ⟨hwf2, Nat.le_trans hgen1 hgen2⟩

/-- **Headline Theorem 3 (`restart_generation_isolated`)**:
    After `iceRestart` increments `activeGeneration`:
    1. Any attempt to directly nominate a stale pair (`pair.generation < restarted.activeGeneration`)
       leaves `selectedPair = none`.
    2. Across ANY subsequent trace of ICE operations (nominations, triggered checks, paced
       checks, and further restarts), NO pair from any stale generation
       (`pair.generation < final.activeGeneration` — and in particular any pair from before
       the restart) can EVER become the active `selectedPair`! -/
theorem restart_generation_isolated (st : IcePacingState) (hwf : st.WF) :
    let restarted := st.iceRestart
    restarted.activeGeneration = st.activeGeneration + 1 ∧
    (∀ pair : CandidatePair, pair.generation < restarted.activeGeneration →
      (restarted.nominatePair pair).selectedPair ≠ some pair) ∧
    (∀ (ops : List IceOp) (pair : CandidatePair),
      pair.generation ≤ st.activeGeneration →
      ((restarted.runOps ops).selectedPair ≠ some pair)) := by
  dsimp only
  have hwfR : st.iceRestart.WF := IcePacingState.wf_step st hwf .iceRestart
  refine ⟨rfl, ?_, ?_⟩
  · intro pair hstale
    simp only [IcePacingState.iceRestart] at hstale
    simp only [IcePacingState.nominatePair, IcePacingState.iceRestart]
    have hne : (pair.generation == st.activeGeneration + 1) = false :=
      beq_false_of_ne (by omega)
    simp [hne]
  · intro ops pair hstale hsel
    rcases IcePacingState.wf_and_gen_runOps st.iceRestart hwfR ops with ⟨hwfF, hgenF⟩
    have hEq := (hwfF.2 pair hsel).1
    have hR : st.iceRestart.activeGeneration = st.activeGeneration + 1 := rfl
    omega

/-- **RFC 8445 §14.2 Pacing Theorem (`pacing_enforces_ta_interval`)**:
    Once a check has been sent, `sendPacedCheck` strictly rejects any attempt earlier than
    `lastCheckMs + taMs`. -/
theorem pacing_enforces_ta_interval (st : IcePacingState) (nowMs : Nat)
    (hsent : st.hasSentCheck = true) (hearly : nowMs < st.lastCheckMs + st.taMs) :
    st.sendPacedCheck nowMs = (st, false) := by
  unfold IcePacingState.sendPacedCheck
  have hnot : ¬ (st.lastCheckMs + st.taMs ≤ nowMs) := by omega
  simp [hsent, hnot]

end RtciFormal.IcePacing
