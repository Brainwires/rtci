/-!
# Formal Verification of DTLS 1.3 Flight Retransmission & Handshake Reassembly Bounds (`rtci-dtls`)

Machine-checked Lean 4 proofs (zero `sorry`, zero custom axioms) of the RFC 9147 flight
retransmission termination, ACK-driven flight/epoch progression, and bounded handshake
fragment reassembly invariants in `rtci-dtls/src/dtls13/` and
`rtci-dtls/src/fragment_buffer/mod.rs`:

1. **Flight Retransmission Termination (`flight_retransmission_terminates`)**:
   - Models RFC 9147 flight state `(flight, epoch, retransmits, maxRetransmits, acked, status)`.
   - Repeated timeouts strictly decrease the termination measure `remainingBudget`
     (`maxRetransmits - retransmits + 1` while `inFlight`) and ALWAYS reach `status = .failed`
     in at most `maxRetransmits + 1` steps.
   - Once `status = .failed`, the state is strictly absorbing.
2. **Monotonic ACK Flight & Epoch Advancement (`ack_advances_flight_monotonically`)**:
   - Receiving a valid complete flight ACK transitions `inFlight → complete`, sets `acked = true`,
     strictly advances `flight` (`flight + 1`), and advances `epoch` monotonically without
     ever regressing across arbitrary flight event traces.
3. **Bounded Handshake Fragment Reassembly (`fragment_reassembly_bounded`)**:
   - Inserting any arbitrary, overlapping, duplicate, or malicious handshake fragment strictly
     preserves `reassemblyBytes ≤ maxHandshakeBytes` across single insertions and arbitrary
     adversarial fragment traces, while cleanly rejecting out-of-range offsets/lengths.
-/

namespace RtciFormal.DtlsFlight

/-! ## 1. RFC 9147 Flight Retransmission State Machine -/

inductive FlightStatus where
  | inFlight
  | complete
  | failed
  deriving DecidableEq, Repr

structure FlightState where
  flight         : Nat
  epoch          : Nat
  retransmits    : Nat
  maxRetransmits : Nat
  acked          : Bool
  status         : FlightStatus
  deriving DecidableEq, Repr

/-- Initializes flight `0` at plaintext epoch `0` in `inFlight` state. -/
def FlightState.init (maxRetransmits : Nat) : FlightState :=
  { flight := 0
    epoch := 0
    retransmits := 0
    maxRetransmits := maxRetransmits
    acked := false
    status := .inFlight }

/-- Termination measure: remaining timeout steps until `failed` while `inFlight`, else `0`. -/
def FlightState.remainingBudget (s : FlightState) : Nat :=
  match s.status with
  | .inFlight => (s.maxRetransmits - s.retransmits) + 1
  | .complete => 0
  | .failed   => 0

/-- Processes one RFC 9147 retransmission timer expiration. -/
def FlightState.onTimeout (s : FlightState) : FlightState :=
  match s.status with
  | .inFlight =>
      if s.retransmits < s.maxRetransmits then
        { s with retransmits := s.retransmits + 1 }
      else
        { s with status := .failed }
  | .complete => s
  | .failed   => s

/-- Iterates `onTimeout` `n` times. -/
def FlightState.repeatTimeouts (s : FlightState) : Nat → FlightState
  | 0     => s
  | n + 1 => s.onTimeout.repeatTimeouts n

/-- Processes an incoming ACK for `ackFlight` transitioning to `nextEpoch ≥ s.epoch`. -/
def FlightState.onAck (s : FlightState) (ackFlight nextEpoch : Nat) : FlightState :=
  match s.status with
  | .inFlight =>
      if ackFlight == s.flight && s.epoch ≤ nextEpoch then
        { s with
            acked := true
            status := .complete
            flight := s.flight + 1
            epoch := nextEpoch }
      else
        s
  | .complete => s
  | .failed   => s

/-- Launches the next handshake flight after the previous flight completed. -/
def FlightState.startNextFlight (s : FlightState) : FlightState :=
  match s.status with
  | .complete =>
      { s with
          retransmits := 0
          acked := false
          status := .inFlight }
  | .inFlight => s
  | .failed   => s

/-- Strict measure decrease on every timeout while `inFlight`. -/
theorem timeout_strictly_decreases_measure (s : FlightState) (hin : s.status = .inFlight) :
    s.onTimeout.remainingBudget < s.remainingBudget ∧
    (s.retransmits < s.maxRetransmits →
      s.maxRetransmits - s.onTimeout.retransmits < s.maxRetransmits - s.retransmits) := by
  unfold FlightState.onTimeout FlightState.remainingBudget
  rw [hin]
  dsimp only
  by_cases hlt : s.retransmits < s.maxRetransmits
  · simp only [hlt, ↓reduceIte]
    exact ⟨by omega, fun _ => by omega⟩
  · simp only [hlt, ↓reduceIte]
    exact ⟨by omega, fun h => False.elim h⟩

private theorem failed_repeatTimeouts (s : FlightState) (hf : s.status = .failed) (n : Nat) :
    (s.repeatTimeouts n).status = .failed := by
  induction n generalizing s with
  | zero => exact hf
  | succ k ih =>
      unfold FlightState.repeatTimeouts FlightState.onTimeout
      rw [hf]
      exact ih s hf

private theorem repeatTimeouts_reaches_failed (s : FlightState) (n : Nat)
    (hin : s.status = .inFlight) (hn : s.remainingBudget ≤ n) :
    (s.repeatTimeouts n).status = .failed := by
  induction n generalizing s with
  | zero =>
      simp only [FlightState.remainingBudget, hin] at hn
      omega
  | succ k ih =>
      unfold FlightState.repeatTimeouts
      have hdec := (timeout_strictly_decreases_measure s hin).1
      cases hst : s.onTimeout.status with
      | failed =>
          exact failed_repeatTimeouts s.onTimeout hst k
      | inFlight =>
          exact ih s.onTimeout hst (by omega)
      | complete =>
          unfold FlightState.onTimeout at hst
          rw [hin] at hst
          dsimp only at hst
          split at hst <;> cases hst

/-- **Headline Theorem 1 (`flight_retransmission_terminates`)**:
    Repeated timeouts from ANY `inFlight` state strictly decrease the measure
    `maxRetransmits - retransmits` and ALWAYS terminate in `status = .failed` in at most
    `maxRetransmits + 1` steps (specifically `(maxRetransmits - retransmits) + 1` steps). -/
theorem flight_retransmission_terminates (s : FlightState) (hin : s.status = .inFlight) :
    (s.repeatTimeouts (s.maxRetransmits + 1)).status = .failed ∧
    (s.repeatTimeouts ((s.maxRetransmits - s.retransmits) + 1)).status = .failed ∧
    s.onTimeout.remainingBudget < s.remainingBudget := by
  have h1 : s.remainingBudget ≤ s.maxRetransmits + 1 := by
    simp only [FlightState.remainingBudget, hin]; omega
  have h2 : s.remainingBudget ≤ (s.maxRetransmits - s.retransmits) + 1 := by
    simp only [FlightState.remainingBudget, hin]; omega
  exact ⟨repeatTimeouts_reaches_failed s (s.maxRetransmits + 1) hin h1,
         repeatTimeouts_reaches_failed s ((s.maxRetransmits - s.retransmits) + 1) hin h2,
         (timeout_strictly_decreases_measure s hin).1⟩

/-! ## 2. Monotonic Flight & Epoch Advancement Under ACKs & Arbitrary Traces -/

inductive FlightEvent where
  | timeout
  | ack (ackFlight nextEpoch : Nat)
  | startNextFlight
  deriving DecidableEq, Repr

def FlightState.step (s : FlightState) (ev : FlightEvent) : FlightState :=
  match ev with
  | .timeout          => s.onTimeout
  | .ack f ep         => s.onAck f ep
  | .startNextFlight  => s.startNextFlight

def FlightState.runTrace (s : FlightState) : List FlightEvent → FlightState
  | [] => s
  | ev :: rest => (s.step ev).runTrace rest

/-- **Headline Theorem 2 (`ack_advances_flight_monotonically`)**:
    1. Receiving a valid complete flight ACK (`ackFlight = s.flight`, `s.epoch ≤ nextEpoch`)
       in `inFlight` transitions `status` from `.inFlight` to `.complete`, sets `acked = true`,
       strictly advances `flight` (`s.flight + 1`), and advances `epoch` monotonically.
    2. Across ANY arbitrary trace of timeouts, ACKs, and flight launches, neither `flight`
       nor `epoch` can ever regress (`s.flight ≤ s'.flight ∧ s.epoch ≤ s'.epoch`). -/
theorem ack_advances_flight_monotonically (s : FlightState) :
    (s.status = .inFlight →
      ∀ nextEpoch, s.epoch ≤ nextEpoch →
        let s' := s.onAck s.flight nextEpoch
        s'.status = .complete ∧
        s'.acked = true ∧
        s'.flight = s.flight + 1 ∧
        s.epoch ≤ s'.epoch) ∧
    (∀ tr : List FlightEvent,
      s.flight ≤ (s.runTrace tr).flight ∧
      s.epoch ≤ (s.runTrace tr).epoch) := by
  constructor
  · intro hin nextEpoch hle
    unfold FlightState.onAck
    rw [hin]
    simp [hle]
  · intro tr
    have hstep : ∀ (st : FlightState) (ev : FlightEvent),
        st.flight ≤ (st.step ev).flight ∧ st.epoch ≤ (st.step ev).epoch := by
      intro st ev
      cases ev with
      | timeout =>
          unfold FlightState.step FlightState.onTimeout
          cases st.status <;> dsimp only
          · split <;> exact ⟨Nat.le_refl _, Nat.le_refl _⟩
          · exact ⟨Nat.le_refl _, Nat.le_refl _⟩
          · exact ⟨Nat.le_refl _, Nat.le_refl _⟩
      | ack f ep =>
          unfold FlightState.step FlightState.onAck
          cases st.status <;> dsimp only
          · by_cases hc : (f == st.flight && st.epoch ≤ ep) = true
            · simp only [hc, ↓reduceIte]
              simp only [Bool.and_eq_true, decide_eq_true_eq] at hc
              exact ⟨by omega, hc.2⟩
            · simp only [hc, Bool.false_eq_true, ↓reduceIte]
              exact ⟨Nat.le_refl _, Nat.le_refl _⟩
          · exact ⟨Nat.le_refl _, Nat.le_refl _⟩
          · exact ⟨Nat.le_refl _, Nat.le_refl _⟩
      | startNextFlight =>
          unfold FlightState.step FlightState.startNextFlight
          cases st.status <;> exact ⟨Nat.le_refl _, Nat.le_refl _⟩
    induction tr generalizing s with
    | nil => exact ⟨Nat.le_refl _, Nat.le_refl _⟩
    | cons ev rest ih =>
        have h1 := hstep s ev
        have h2 := ih (s.step ev)
        exact ⟨Nat.le_trans h1.1 h2.1, Nat.le_trans h1.2 h2.2⟩

/-- Once a flight fails, no subsequent event can ever resurrect it. -/
theorem failed_flight_absorbing (s : FlightState) (hf : s.status = .failed)
    (tr : List FlightEvent) :
    (s.runTrace tr).status = .failed := by
  induction tr generalizing s with
  | nil => exact hf
  | cons ev rest ih =>
      have hst : (s.step ev).status = .failed := by
        cases ev <;> simp [FlightState.step, FlightState.onTimeout, FlightState.onAck,
          FlightState.startNextFlight, hf]
      exact ih (s.step ev) hst

/-! ## 3. Bounded Handshake Message Fragment Reassembler -/

/-- Incoming DTLS handshake fragment header (`rtci-dtls/src/fragment_buffer/mod.rs`). -/
structure HandshakeFragment where
  msgSeq     : Nat
  msgLen     : Nat
  fragOffset : Nat
  fragLen    : Nat
  deriving DecidableEq, Repr

/-- Result of inserting a handshake fragment into `ReassemblyBuf`. -/
inductive InsertOutcome where
  | accepted (addedBytes : Nat)
  | rejectedOutOfRange
  | rejectedOverBudget
  deriving DecidableEq, Repr

/-- Handshake message fragment reassembler with strict byte ceiling `maxHandshakeBytes`
    and per-message length ceiling `maxMsgBytes`. -/
structure ReassemblyBuf where
  maxHandshakeBytes : Nat
  maxMsgBytes       : Nat
  fragments         : List HandshakeFragment
  reassemblyBytes   : Nat
  deriving DecidableEq, Repr

def ReassemblyBuf.empty (maxHandshakeBytes maxMsgBytes : Nat) : ReassemblyBuf :=
  { maxHandshakeBytes, maxMsgBytes, fragments := [], reassemblyBytes := 0 }

/-- Well-formedness invariant: total buffered bytes never exceed `maxHandshakeBytes`,
    and every stored fragment is in-range and non-empty. -/
def ReassemblyBuf.WF (b : ReassemblyBuf) : Prop :=
  b.reassemblyBytes ≤ b.maxHandshakeBytes ∧
  ∀ f ∈ b.fragments,
    0 < f.msgLen ∧ f.msgLen ≤ b.maxMsgBytes ∧
    0 < f.fragLen ∧ f.fragOffset + f.fragLen ≤ f.msgLen

theorem ReassemblyBuf.wf_empty (maxHandshakeBytes maxMsgBytes : Nat) :
    (ReassemblyBuf.empty maxHandshakeBytes maxMsgBytes).WF := by
  refine ⟨Nat.zero_le _, ?_⟩
  intro f hf; cases hf

/-- Computes the overlap length between two byte intervals `[o1, o1 + l1)` and `[o2, o2 + l2)`. -/
def intervalOverlap (o1 l1 o2 l2 : Nat) : Nat :=
  let lo := max o1 o2
  let hi := min (o1 + l1) (o2 + l2)
  hi - lo

/-- Computes how many newly accounted bytes fragment `f` adds to `b` (never exceeding `f.fragLen`,
    accounting for exact duplicates / overlapping ranges against existing fragments of the
    same `msgSeq`). -/
def newlyCoveredBytes (existing : List HandshakeFragment) (f : HandshakeFragment) : Nat :=
  let maxOv := existing.foldl (fun acc e =>
    if e.msgSeq == f.msgSeq then
      max acc (intervalOverlap e.fragOffset e.fragLen f.fragOffset f.fragLen)
    else acc) 0
  f.fragLen - maxOv

/-- Inserts a handshake fragment into `ReassemblyBuf`:
    1. Rejects out-of-range offsets/lengths (`msgLen = 0`, `msgLen > maxMsgBytes`, `fragLen = 0`,
       or `fragOffset + fragLen > msgLen`).
    2. Rejects any fragment whose newly covered bytes would push `reassemblyBytes` above
       `maxHandshakeBytes`.
    3. Otherwise stores the fragment and accounts its newly covered bytes. -/
def ReassemblyBuf.insertFragment (b : ReassemblyBuf) (f : HandshakeFragment) :
    ReassemblyBuf × InsertOutcome :=
  if f.msgLen == 0 || f.msgLen > b.maxMsgBytes ||
     f.fragLen == 0 || f.fragOffset + f.fragLen > f.msgLen then
    (b, .rejectedOutOfRange)
  else
    let added := newlyCoveredBytes b.fragments f
    if b.reassemblyBytes + added > b.maxHandshakeBytes then
      (b, .rejectedOverBudget)
    else
      ({ b with
          fragments := f :: b.fragments
          reassemblyBytes := b.reassemblyBytes + added },
       .accepted added)

/-- Runs a sequence of arbitrary (possibly overlapping, duplicate, or malicious) fragments. -/
def ReassemblyBuf.insertTrace (b : ReassemblyBuf) : List HandshakeFragment → ReassemblyBuf
  | [] => b
  | f :: rest => (b.insertFragment f).1.insertTrace rest

/-- Out-of-range offsets or lengths are always cleanly rejected with zero state mutation. -/
theorem out_of_range_fragment_rejected (b : ReassemblyBuf) (f : HandshakeFragment)
    (hbad : f.msgLen = 0 ∨ f.msgLen > b.maxMsgBytes ∨
            f.fragLen = 0 ∨ f.fragOffset + f.fragLen > f.msgLen) :
    b.insertFragment f = (b, .rejectedOutOfRange) := by
  unfold ReassemblyBuf.insertFragment
  have hcond : (f.msgLen == 0 || f.msgLen > b.maxMsgBytes ||
      f.fragLen == 0 || f.fragOffset + f.fragLen > f.msgLen) = true := by
    simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq]
    rcases hbad with h1 | h2 | h3 | h4
    · exact Or.inl (Or.inl (Or.inl h1))
    · exact Or.inl (Or.inl (Or.inr h2))
    · exact Or.inl (Or.inr h3)
    · exact Or.inr h4
  simp [hcond]

/-- Single insertion preserves `ReassemblyBuf.WF`. -/
theorem ReassemblyBuf.wf_insertFragment (b : ReassemblyBuf) (hwf : b.WF)
    (f : HandshakeFragment) :
    (b.insertFragment f).1.WF := by
  unfold insertFragment
  by_cases hbad : (f.msgLen == 0 || f.msgLen > b.maxMsgBytes ||
      f.fragLen == 0 || f.fragOffset + f.fragLen > f.msgLen) = true
  · simp only [hbad, ↓reduceIte]
    exact hwf
  · simp only [hbad, Bool.false_eq_true, ↓reduceIte]
    simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq, not_or] at hbad
    rcases hbad with ⟨⟨⟨hml0, hmlMax⟩, hfl0⟩, hrange⟩
    by_cases hover : b.reassemblyBytes + newlyCoveredBytes b.fragments f > b.maxHandshakeBytes
    · simp only [hover, ↓reduceIte]
      exact hwf
    · simp only [hover, ↓reduceIte]
      unfold WF
      dsimp only
      refine ⟨by omega, ?_⟩
      intro g hg
      simp only [List.mem_cons] at hg
      rcases hg with rfl | hgold
      · exact ⟨by omega, by omega, by omega, by omega⟩
      · exact hwf.2 g hgold

/-- **Headline Theorem 3 (`fragment_reassembly_bounded`)**:
    Inserting ANY arbitrary sequence of fragments (including overlapping, duplicate,
    out-of-range, or adversarial oversized fragments) preserves `WF` and strictly
    maintains `reassemblyBytes ≤ maxHandshakeBytes` while rejecting out-of-range
    offsets/lengths cleanly. -/
theorem fragment_reassembly_bounded (b : ReassemblyBuf) (hwf : b.WF)
    (frags : List HandshakeFragment) :
    (b.insertTrace frags).WF ∧
    (b.insertTrace frags).reassemblyBytes ≤ b.maxHandshakeBytes := by
  have hmax : ∀ (buf : ReassemblyBuf) (fs : List HandshakeFragment),
      (buf.insertTrace fs).maxHandshakeBytes = buf.maxHandshakeBytes := by
    intro buf fs
    induction fs generalizing buf with
    | nil => rfl
    | cons f rest ih =>
        have h1 : (buf.insertFragment f).1.maxHandshakeBytes = buf.maxHandshakeBytes := by
          unfold ReassemblyBuf.insertFragment
          split
          · rfl
          · dsimp only; split <;> rfl
        rw [ReassemblyBuf.insertTrace, ih, h1]
  have hwfTrace : (b.insertTrace frags).WF := by
    induction frags generalizing b with
    | nil => exact hwf
    | cons f rest ih =>
        exact ih (b.insertFragment f).1 (b.wf_insertFragment hwf f)
  refine ⟨hwfTrace, ?_⟩
  have hle := hwfTrace.1
  rw [hmax b frags] at hle
  exact hle

end RtciFormal.DtlsFlight
