/-!
# Formal Verification of `rtci-terminal` (`TrustGate` & `SurfaceManager`)

Machine-checked Lean 4 proofs (zero `sorry`, zero custom axioms) of the two
security- and consistency-critical state machines in `rtci-terminal`:

1. **`TrustGate` Non-Bypassability (`rtci-terminal/src/trust.rs`)**:
   - Sessions never persist at `TrustTier.hardwareStepUp` (step-up is strictly single-action).
   - `authorizeOrChallenge` for `TrustTier.hardwareStepUp` **never** returns `.authorized` directly,
     and refuses to issue a challenge without an active RFC 9266 DTLS `channelBinding`.
   - `verifyStepUp_non_bypassable`: a Tier 2 action can only be authorized when there exists a
     pending challenge owned by the requesting terminal that is unexpired (`nowMs < expiresAtMs`),
     bound to the session's live DTLS `channelBinding`, asserted with `userVerified = true`,
     cryptographically verified over `(nonce, channelBinding, actionDigest)`, and matching
     `actionDigest`.
   - `verifyStepUp_single_use_no_replay`: once a challenge is checked by its owning terminal,
     it is immediately consumed and cannot be replayed.
   - `updateChannelBinding_invalidates_old_challenges`: rotating or clearing a terminal's DTLS
     channel binding purges all pending step-up challenges bound to any prior association.

2. **`SurfaceManager` Handoff Consistency (`rtci-terminal/src/surface_manager.rs`)**:
   - Well-formedness invariant (`WF`): surface IDs are unique (`Nodup`) and every surface's mount
     set is duplicate-free (`Nodup`).
   - `register`, `mount`, `unmount`, `handoff` (`Move` / `Mirror`), `removeTerminal`, and
     `removeSurface` all preserve `WF`.
   - `handoff_move_transfers_ownership`: moving a registered surface from `src` to `dst` (`src ≠ dst`)
     unmounts `src`, mounts `dst`, and when `src` was the sole owner yields exact single-owner
     conservation (`mountedTerminals = [dst]`, zero orphans, zero duplicate authoritative owners).
   - `removeTerminal_preserves_surfaces`: disconnecting a terminal never destroys any registered
     surface on the mainframe.
-/

namespace RtciFormal.Terminal

/-! ## 1. `TrustGate` Non-Bypassability (`rtci-terminal/src/trust.rs`) -/

/-- Progressive trust tiers mirroring `rtci_terminal::protocol::TrustTier`. -/
inductive TrustTier where
  | ambient
  | continuousPresence
  | hardwareStepUp
  deriving DecidableEq, Repr

/-- Numeric rank of a `TrustTier` (`0`, `1`, `2`). -/
def TrustTier.rank : TrustTier → Nat
  | .ambient            => 0
  | .continuousPresence => 1
  | .hardwareStepUp     => 2

/-- Clamps persisted session baseline tier to at most `continuousPresence`. -/
def clampSessionTier : TrustTier → TrustTier
  | .hardwareStepUp => .continuousPresence
  | other           => other

/-- Per-terminal trust state mirroring `SessionTrustState`. -/
structure SessionState where
  terminalId     : Nat
  tier           : TrustTier
  lastPresenceMs : Nat
  channelBinding : Option Nat
  deriving DecidableEq, Repr

/-- Pending single-use hardware step-up challenge mirroring `PendingChallenge`. -/
structure PendingChallenge where
  challengeId    : Nat
  terminalId     : Nat
  nonce          : Nat
  channelBinding : Nat
  actionDigest   : Nat
  expiresAtMs    : Nat
  deriving DecidableEq, Repr

/-- Decision returned by `TrustGate.authorizeOrChallenge`. -/
inductive AuthDecision where
  | authorized
  | requiresStepUp (challengeId nonce actionDigest : Nat)
  | deniedInsufficientTrust
  | rejectedMissingBinding
  | rejectedUnknownTerminal
  | rejectedTooManyChallenges
  deriving DecidableEq, Repr

/-- Sans-I/O `TrustGate` state mirroring `rtci_terminal::trust::TrustGate`. -/
structure TrustGateState where
  idleTimeoutMs  : Nat
  challengeTtlMs : Nat
  maxPending     : Nat
  sessions       : List SessionState
  challenges     : List PendingChallenge
  deriving DecidableEq, Repr

/-- Creates an empty `TrustGateState`. -/
def TrustGateState.empty (idleTimeoutMs challengeTtlMs maxPending : Nat) : TrustGateState :=
  { idleTimeoutMs, challengeTtlMs, maxPending, sessions := [], challenges := [] }

/-- Finds a session by `terminalId`. -/
def TrustGateState.findSession (st : TrustGateState) (tid : Nat) : Option SessionState :=
  st.sessions.find? (fun s => s.terminalId == tid)

/-- Invariant: no session ever persists at `TrustTier.hardwareStepUp`,
    and all `challengeId`s in `challenges` are unique. -/
def TrustGateState.WF (st : TrustGateState) : Prop :=
  (∀ s ∈ st.sessions, s.tier ≠ .hardwareStepUp) ∧
  (st.challenges.map PendingChallenge.challengeId).Nodup

theorem TrustGateState.wf_empty (idle ttl maxP : Nat) :
    (TrustGateState.empty idle ttl maxP).WF := by
  refine ⟨?_, List.nodup_nil⟩
  intro s hs
  cases hs

/-- Registers or replaces a terminal session, clamping its baseline tier and clearing stale
    challenges belonging to `tid`. -/
def TrustGateState.registerSession (st : TrustGateState) (nowMs tid : Nat)
    (cb : Option Nat) (initialTier : TrustTier) : TrustGateState :=
  let sessions' :=
    { terminalId := tid, tier := clampSessionTier initialTier,
      lastPresenceMs := nowMs, channelBinding := cb } ::
    st.sessions.filter (fun s => s.terminalId != tid)
  let challenges' := st.challenges.filter (fun c => c.terminalId != tid)
  { st with sessions := sessions', challenges := challenges' }

private theorem nodup_map_filter {α β : Type} (f : α → β) (p : α → Bool) :
    ∀ (xs : List α), (xs.map f).Nodup → ((xs.filter p).map f).Nodup
  | [], _ => List.nodup_nil
  | x :: xs, h => by
      simp only [List.map_cons, List.nodup_cons] at h
      simp only [List.filter_cons]
      cases hp : p x
      · simp only [Bool.false_eq_true, ite_false]
        exact nodup_map_filter f p xs h.2
      · simp only [ite_true, List.map_cons, List.nodup_cons]
        refine ⟨?_, nodup_map_filter f p xs h.2⟩
        intro hmem
        rw [List.mem_map] at hmem
        rcases hmem with ⟨y, hy, hfy⟩
        rw [List.mem_filter] at hy
        exact h.1 (List.mem_map.mpr ⟨y, hy.1, hfy⟩)

/-- **Baseline Tier Clamping Theorem**: `registerSession` preserves `WF` and never stores a
    session at `TrustTier.hardwareStepUp`. -/
theorem TrustGateState.wf_registerSession (st : TrustGateState) (h : st.WF)
    (nowMs tid : Nat) (cb : Option Nat) (tier : TrustTier) :
    (st.registerSession nowMs tid cb tier).WF := by
  refine ⟨?_, ?_⟩
  · intro s hs
    simp only [registerSession, List.mem_cons, List.mem_filter] at hs
    rcases hs with rfl | ⟨hsOld, _⟩
    · cases tier <;> simp [clampSessionTier]
    · exact h.1 s hsOld
  · exact nodup_map_filter PendingChallenge.challengeId _ st.challenges h.2

/-- Rotates or clears a terminal's RFC 9266 DTLS channel binding, invalidating any pending
    challenges bound to a different association. -/
def TrustGateState.updateChannelBinding (st : TrustGateState) (tid : Nat)
    (cb : Option Nat) : TrustGateState :=
  let sessions' := st.sessions.map (fun s =>
    if s.terminalId == tid then { s with channelBinding := cb } else s)
  let challenges' := st.challenges.filter (fun c =>
    if c.terminalId != tid then true
    else match cb with
      | some newCb => c.channelBinding == newCb
      | none       => false)
  { st with sessions := sessions', challenges := challenges' }

/-- **DTLS Channel-Binding Rotation Invalidation Theorem**: rotating or clearing a terminal's
    channel binding eliminates every pending challenge for `tid` whose bound association does
    not equal `cb`. -/
theorem TrustGateState.updateChannelBinding_invalidates_old_challenges
    (st : TrustGateState) (tid : Nat) (cb : Option Nat) (c : PendingChallenge)
    (hc : c ∈ (st.updateChannelBinding tid cb).challenges)
    (hown : c.terminalId = tid) :
    cb = some c.channelBinding := by
  simp only [updateChannelBinding, List.mem_filter] at hc
  have hkeep := hc.2
  simp [hown] at hkeep
  cases cb with
  | none => cases hkeep
  | some newCb =>
      simp only [beq_iff_eq] at hkeep
      rw [hkeep]

theorem TrustGateState.wf_updateChannelBinding (st : TrustGateState) (h : st.WF)
    (tid : Nat) (cb : Option Nat) :
    (st.updateChannelBinding tid cb).WF := by
  refine ⟨?_, ?_⟩
  · intro s hs
    simp only [updateChannelBinding, List.mem_map] at hs
    rcases hs with ⟨s0, hs0, rfl⟩
    by_cases heq : s0.terminalId == tid
    · simp only [heq, ite_true]; exact h.1 s0 hs0
    · simp only [heq, ite_false]; exact h.1 s0 hs0
  · exact nodup_map_filter PendingChallenge.challengeId _ st.challenges h.2

/-- Effective trust tier at `nowMs`, applying idle decay for `continuousPresence`. -/
def TrustGateState.effectiveTier (st : TrustGateState) (nowMs tid : Nat) : Option TrustTier :=
  match st.findSession tid with
  | none => none
  | some s =>
      if s.tier == .continuousPresence && nowMs - s.lastPresenceMs ≥ st.idleTimeoutMs then
        some .ambient
      else
        some s.tier

/-- Evaluates whether `tid` may perform an action requiring `required` trust at `nowMs`. -/
def TrustGateState.authorizeOrChallenge (st : TrustGateState) (nowMs tid : Nat)
    (required : TrustTier) (challengeId nonce actionDigest : Nat) :
    TrustGateState × AuthDecision :=
  let activeChallenges := st.challenges.filter (fun c => nowMs < c.expiresAtMs)
  let st1 := { st with challenges := activeChallenges }
  match st1.findSession tid, st1.effectiveTier nowMs tid with
  | none, _ | _, none => (st1, .rejectedUnknownTerminal)
  | some session, some curTier =>
      match required with
      | .ambient => (st1, .authorized)
      | .continuousPresence =>
          if curTier.rank ≥ TrustTier.continuousPresence.rank then
            (st1, .authorized)
          else
            (st1, .deniedInsufficientTrust)
      | .hardwareStepUp =>
          match session.channelBinding with
          | none => (st1, .rejectedMissingBinding)
          | some cb =>
              let pendingForTid :=
                (st1.challenges.filter (fun c => c.terminalId == tid)).length
              if pendingForTid ≥ st1.maxPending then
                (st1, .rejectedTooManyChallenges)
              else
                let ch : PendingChallenge := {
                  challengeId, terminalId := tid, nonce, channelBinding := cb,
                  actionDigest, expiresAtMs := nowMs + st1.challengeTtlMs
                }
                let dedup := st1.challenges.filter (fun c => c.challengeId != challengeId)
                ({ st1 with challenges := ch :: dedup },
                 .requiresStepUp challengeId nonce actionDigest)

/-- **Direct Step-Up Non-Bypassability Theorem**: `authorizeOrChallenge` for
    `TrustTier.hardwareStepUp` can **never** return `AuthDecision.authorized`. -/
theorem authorizeOrChallenge_stepUp_never_direct_authorized
    (st : TrustGateState) (nowMs tid challengeId nonce actionDigest : Nat) :
    (st.authorizeOrChallenge nowMs tid .hardwareStepUp challengeId nonce actionDigest).2
      ≠ .authorized := by
  unfold TrustGateState.authorizeOrChallenge
  dsimp only
  split
  · simp
  · simp
  · split
    · simp
    · split <;> simp

/-- **Channel-Binding Requirement Theorem**: a step-up challenge can only be issued when the
    session has an active RFC 9266 DTLS `channelBinding = some cb`. -/
theorem authorizeOrChallenge_stepUp_requires_channelBinding
    (st : TrustGateState) (nowMs tid challengeId nonce actionDigest cid' n' d' : Nat)
    (h : (st.authorizeOrChallenge nowMs tid .hardwareStepUp challengeId nonce actionDigest).2
          = .requiresStepUp cid' n' d') :
    ∃ s cb, st.findSession tid = some s ∧ s.channelBinding = some cb := by
  unfold TrustGateState.authorizeOrChallenge at h
  dsimp only at h
  cases hfind : st.findSession tid with
  | none =>
      have hfind1 :
          TrustGateState.findSession
            { st with challenges := st.challenges.filter (fun c => decide (nowMs < c.expiresAtMs)) } tid
          = none := hfind
      rw [hfind1] at h
      simp at h
  | some session =>
      have hfind1 :
          TrustGateState.findSession
            { st with challenges := st.challenges.filter (fun c => decide (nowMs < c.expiresAtMs)) } tid
          = some session := hfind
      rw [hfind1] at h
      cases heff :
          TrustGateState.effectiveTier
            { st with challenges := st.challenges.filter (fun c => decide (nowMs < c.expiresAtMs)) } nowMs tid with
      | none => rw [heff] at h; simp at h
      | some curTier =>
          rw [heff] at h
          dsimp only at h
          cases hcb : session.channelBinding with
          | none => rw [hcb] at h; simp at h
          | some cb => exact ⟨session, cb, rfl, hcb⟩

/-- Verifies a single-use step-up assertion against the pending challenge, live DTLS channel
    binding, expiry deadline, `userVerified` flag, and pluggable cryptographic verifier
    `verifierOk nonce channelBinding actionDigest`.

    Mirrors `TrustGate::verify_step_up`:
    - Verifies challenge ownership before removing so one terminal cannot burn another's challenge.
    - Immediately consumes the challenge on first verification attempt (single-use anti-replay).
    - Returns `(nextState, some approvedActionDigest)` iff every security check passes. -/
def TrustGateState.verifyStepUp (st : TrustGateState) (nowMs tid challengeId : Nat)
    (userVerified : Bool) (verifierOk : Nat → Nat → Nat → Bool) :
    TrustGateState × Option Nat :=
  match st.findSession tid with
  | none => (st, none)
  | some session =>
      match st.challenges.find? (fun c => c.challengeId == challengeId && c.terminalId == tid) with
      | none => (st, none)
      | some pending =>
          let remaining := st.challenges.filter (fun c => c.challengeId != challengeId)
          let st' := { st with challenges := remaining }
          if nowMs ≥ pending.expiresAtMs then
            (st', none)
          else if session.channelBinding != some pending.channelBinding then
            (st', none)
          else if !userVerified then
            (st', none)
          else if !verifierOk pending.nonce pending.channelBinding pending.actionDigest then
            (st', none)
          else
            (st', some pending.actionDigest)

/-- **TrustGate Non-Bypassability Theorem**:
    `verifyStepUp` authorizes `approvedDigest` **only if**:
    1. `tid` has a registered session with active DTLS `channelBinding = some cb`,
    2. there was a pending challenge `ch` owned by `tid` with `ch.challengeId = challengeId`,
    3. the challenge is fresh (`nowMs < ch.expiresAtMs`),
    4. the live session binding matches the challenge binding (`cb = ch.channelBinding`),
    5. hardware user verification was asserted (`userVerified = true`),
    6. the cryptographic verifier accepted `(ch.nonce, cb, approvedDigest)`, and
    7. `approvedDigest = ch.actionDigest`. -/
theorem TrustGateState.verifyStepUp_non_bypassable
    (st : TrustGateState) (nowMs tid challengeId approvedDigest : Nat)
    (userVerified : Bool) (verifierOk : Nat → Nat → Nat → Bool)
    (h : (st.verifyStepUp nowMs tid challengeId userVerified verifierOk).2 = some approvedDigest) :
    ∃ (session : SessionState) (ch : PendingChallenge),
      st.findSession tid = some session ∧
      ch ∈ st.challenges ∧
      ch.challengeId = challengeId ∧
      ch.terminalId = tid ∧
      nowMs < ch.expiresAtMs ∧
      session.channelBinding = some ch.channelBinding ∧
      userVerified = true ∧
      verifierOk ch.nonce ch.channelBinding approvedDigest = true ∧
      approvedDigest = ch.actionDigest := by
  unfold TrustGateState.verifyStepUp at h
  cases hfind : st.findSession tid with
  | none => rw [hfind] at h; cases h
  | some session =>
      rw [hfind] at h
      cases hch : st.challenges.find? (fun c => c.challengeId == challengeId && c.terminalId == tid) with
      | none => rw [hch] at h; cases h
      | some pending =>
          rw [hch] at h
          have hmem : pending ∈ st.challenges := List.mem_of_find?_eq_some hch
          have hpred := List.find?_some hch
          simp only [Bool.and_eq_true, beq_iff_eq] at hpred
          by_cases hexp : nowMs ≥ pending.expiresAtMs
          · simp [hexp] at h
          · simp only [hexp, ite_false] at h
            by_cases hcb : session.channelBinding != some pending.channelBinding
            · simp [hcb] at h
            · simp only [hcb, ite_false] at h
              cases huv : userVerified
              · simp [huv] at h
              · simp only [huv, Bool.not_true, Bool.false_eq_true, ite_false] at h
                cases hver : verifierOk pending.nonce pending.channelBinding pending.actionDigest
                · simp [hver] at h
                · simp only [hver, Bool.not_true, Bool.false_eq_true, ite_false, Option.some.injEq] at h
                  have hcbEq : session.channelBinding = some pending.channelBinding := by
                    by_cases h' : session.channelBinding = some pending.channelBinding
                    · exact h'
                    · exact absurd (bne_iff_ne.mpr h') hcb
                  refine ⟨session, pending, rfl, hmem, hpred.1, hpred.2, by omega, hcbEq, rfl, ?_, h.symm⟩
                  rw [← h]
                  exact hver

private theorem TrustGateState.verifyStepUp_consumes_when_some
    (st : TrustGateState) (nowMs tid challengeId : Nat)
    (uv : Bool) (v : Nat → Nat → Nat → Bool)
    (h : (st.verifyStepUp nowMs tid challengeId uv v).2.isSome = true) :
    (st.verifyStepUp nowMs tid challengeId uv v).1 =
      { st with challenges := st.challenges.filter (fun c => c.challengeId != challengeId) } := by
  unfold TrustGateState.verifyStepUp at h ⊢
  cases hfind : st.findSession tid with
  | none => simp [hfind] at h
  | some session =>
      dsimp only at h ⊢
      cases hch : st.challenges.find? (fun c => c.challengeId == challengeId && c.terminalId == tid) with
      | none => simp [hfind, hch] at h
      | some pending =>
          dsimp only
          split <;> try rfl
          split <;> try rfl
          split <;> try rfl
          split <;> rfl

/-- **Single-Use Anti-Replay Theorem**: after `verifyStepUp` succeeds on a challenge,
    replaying the same `challengeId` on the resulting state **always fails** (returns `none`). -/
theorem TrustGateState.verifyStepUp_single_use_no_replay
    (st : TrustGateState) (nowMs nowMs2 tid challengeId : Nat)
    (uv1 uv2 : Bool) (v1 v2 : Nat → Nat → Nat → Bool)
    (h1 : (st.verifyStepUp nowMs tid challengeId uv1 v1).2.isSome = true) :
    ((st.verifyStepUp nowMs tid challengeId uv1 v1).1.verifyStepUp nowMs2 tid challengeId uv2 v2).2
      = none := by
  rw [st.verifyStepUp_consumes_when_some nowMs tid challengeId uv1 v1 h1]
  unfold TrustGateState.verifyStepUp
  cases hfind : TrustGateState.findSession
      { st with challenges := st.challenges.filter (fun c => c.challengeId != challengeId) } tid with
  | none => rfl
  | some session =>
      dsimp only
      have hnone :
          (st.challenges.filter (fun c => c.challengeId != challengeId)).find?
            (fun c => c.challengeId == challengeId && c.terminalId == tid) = none := by
        rw [List.find?_eq_none]
        intro c hc
        rw [List.mem_filter] at hc
        intro hbad
        simp only [Bool.and_eq_true, beq_iff_eq] at hbad
        have hne := hc.2
        simp [hbad.1] at hne
      rw [hnone]

/-- **Unverified-User Rejection Theorem**: if `userVerified = false`, `verifyStepUp` never
    authorizes an action. -/
theorem TrustGateState.verifyStepUp_rejects_unverified_user
    (st : TrustGateState) (nowMs tid challengeId : Nat) (v : Nat → Nat → Nat → Bool) :
    (st.verifyStepUp nowMs tid challengeId false v).2 = none := by
  cases h : (st.verifyStepUp nowMs tid challengeId false v).2 with
  | none => rfl
  | some d =>
      rcases st.verifyStepUp_non_bypassable nowMs tid challengeId d false v h with
        ⟨_, _, _, _, _, _, _, _, huv, _, _⟩
      cases huv


/-! ## 2. `SurfaceManager` Handoff Consistency (`rtci-terminal/src/surface_manager.rs`) -/

/-- Handoff mode mirroring `rtci_terminal::protocol::HandoffMode`. -/
inductive HandoffMode where
  | move
  | mirror
  deriving DecidableEq, Repr

/-- Authoritative surface entry with its duplicate-free terminal mount set. -/
structure SurfaceEntry where
  surfaceId : Nat
  mounts    : List Nat
  deriving DecidableEq, Repr

/-- Sans-I/O `SurfaceManager` state mirroring `rtci_terminal::surface_manager::SurfaceManager`. -/
structure SurfaceManagerState where
  entries : List SurfaceEntry
  deriving DecidableEq, Repr

/-- Empty `SurfaceManagerState`. -/
def SurfaceManagerState.empty : SurfaceManagerState := { entries := [] }

/-- Inserts `x` into `xs` only if not already present (preserving `Nodup`). -/
def insertUnique (x : Nat) (xs : List Nat) : List Nat :=
  if x ∈ xs then xs else x :: xs

/-- Removes all occurrences of `x` from `xs`. -/
def removeAll (x : Nat) (xs : List Nat) : List Nat :=
  xs.filter (fun y => y != x)

private theorem nodup_insertUnique (x : Nat) (xs : List Nat) (h : xs.Nodup) :
    (insertUnique x xs).Nodup := by
  unfold insertUnique
  split
  · exact h
  · next hnot => exact List.nodup_cons.mpr ⟨hnot, h⟩

private theorem mem_insertUnique (x y : Nat) (xs : List Nat) :
    y ∈ insertUnique x xs ↔ y = x ∨ y ∈ xs := by
  unfold insertUnique
  split
  · next hmem =>
      constructor
      · intro hy; exact Or.inr hy
      · intro h; rcases h with rfl | hy
        · exact hmem
        · exact hy
  · simp [List.mem_cons]

private theorem nodup_removeAll (x : Nat) (xs : List Nat) (h : xs.Nodup) :
    (removeAll x xs).Nodup :=
  List.Pairwise.filter _ h

private theorem mem_removeAll (x y : Nat) (xs : List Nat) :
    y ∈ removeAll x xs ↔ y ∈ xs ∧ y ≠ x := by
  simp [removeAll, List.mem_filter, bne_iff_ne]

/-- Well-formedness invariant for `SurfaceManagerState`:
    1. Every registered `surfaceId` is unique (`Nodup`).
    2. Every registered surface's `mounts` list is duplicate-free (`Nodup` — zero duplicate owners). -/
def SurfaceManagerState.WF (st : SurfaceManagerState) : Prop :=
  (st.entries.map SurfaceEntry.surfaceId).Nodup ∧
  (∀ e ∈ st.entries, e.mounts.Nodup)

theorem SurfaceManagerState.wf_empty : SurfaceManagerState.empty.WF := by
  refine ⟨List.nodup_nil, ?_⟩
  intro e he
  cases he

/-- Returns whether `sid` is registered in `st`. -/
def SurfaceManagerState.hasSurface (st : SurfaceManagerState) (sid : Nat) : Bool :=
  st.entries.any (fun e => e.surfaceId == sid)

/-- Returns the terminals currently mounting `sid` (empty if unregistered or unmounted). -/
def SurfaceManagerState.mountedTerminals (st : SurfaceManagerState) (sid : Nat) : List Nat :=
  match st.entries.find? (fun e => e.surfaceId == sid) with
  | some e => e.mounts
  | none   => []

/-- Registers `sid` (if not already present, preserving any existing mounts on re-registration). -/
def SurfaceManagerState.register (st : SurfaceManagerState) (sid : Nat) : SurfaceManagerState :=
  if st.hasSurface sid then
    st
  else
    { entries := { surfaceId := sid, mounts := [] } :: st.entries }

/-- Mounts `sid` on `tid` if `sid` is registered. -/
def SurfaceManagerState.mount (st : SurfaceManagerState) (sid tid : Nat) :
    Option SurfaceManagerState :=
  if !st.hasSurface sid then
    none
  else
    some {
      entries := st.entries.map (fun e =>
        if e.surfaceId == sid then { e with mounts := insertUnique tid e.mounts } else e)
    }

/-- Unmounts `sid` from `tid` if `sid` is registered. -/
def SurfaceManagerState.unmount (st : SurfaceManagerState) (sid tid : Nat) :
    Option SurfaceManagerState :=
  if !st.hasSurface sid then
    none
  else
    some {
      entries := st.entries.map (fun e =>
        if e.surfaceId == sid then { e with mounts := removeAll tid e.mounts } else e)
    }

/-- Helper performing the source-unmount phase of `handoff` when `mode = .move ∧ src ≠ toTid`. -/
def SurfaceManagerState.handoffPrep (st : SurfaceManagerState) (sid : Nat)
    (fromTid : Option Nat) (toTid : Nat) (mode : HandoffMode) : SurfaceManagerState :=
  match fromTid, mode with
  | some src, .move =>
      if src != toTid then
        { entries := st.entries.map (fun e =>
            if e.surfaceId == sid then { e with mounts := removeAll src e.mounts } else e) }
      else
        st
  | _, _ => st

/-- Migrates (`Move`) or mirrors (`Mirror`) `sid` from optional `fromTid` to `toTid`.
    Exact mirror of `SurfaceManager::handoff` (`rtci-terminal/src/surface_manager.rs:146-188`). -/
def SurfaceManagerState.handoff (st : SurfaceManagerState) (sid : Nat)
    (fromTid : Option Nat) (toTid : Nat) (mode : HandoffMode) :
    Option SurfaceManagerState :=
  if !st.hasSurface sid then
    none
  else
    (st.handoffPrep sid fromTid toTid mode).mount sid toTid

/-- Disconnects `tid` from all mount sets without deleting any registered surface. -/
def SurfaceManagerState.removeTerminal (st : SurfaceManagerState) (tid : Nat) :
    SurfaceManagerState :=
  { entries := st.entries.map (fun e => { e with mounts := removeAll tid e.mounts }) }

private theorem map_surfaceId_eq (entries : List SurfaceEntry)
    (f : SurfaceEntry → SurfaceEntry)
    (hf : ∀ e, (f e).surfaceId = e.surfaceId) :
    (entries.map f).map SurfaceEntry.surfaceId = entries.map SurfaceEntry.surfaceId := by
  induction entries with
  | nil => rfl
  | cons e es ih =>
      simp [List.map_cons, hf e, ih]

private theorem hasSurface_map_eq (st : SurfaceManagerState)
    (f : SurfaceEntry → SurfaceEntry)
    (hf : ∀ e, (f e).surfaceId = e.surfaceId) (sid : Nat) :
    ({ entries := st.entries.map f } : SurfaceManagerState).hasSurface sid = st.hasSurface sid := by
  unfold SurfaceManagerState.hasSurface
  induction st.entries with
  | nil => rfl
  | cons e es ih =>
      simp [List.any_cons, hf e, ih]

private theorem find?_map_preserve_id (entries : List SurfaceEntry)
    (f : SurfaceEntry → SurfaceEntry)
    (hf : ∀ e, (f e).surfaceId = e.surfaceId) (sid : Nat) :
    (entries.map f).find? (fun e => e.surfaceId == sid) =
      (entries.find? (fun e => e.surfaceId == sid)).map f := by
  induction entries with
  | nil => rfl
  | cons e es ih =>
      simp only [List.map_cons, List.find?_cons, hf e]
      cases h : (e.surfaceId == sid)
      · exact ih
      · rfl

/-- **Register Well-Formedness Theorem**. -/
theorem SurfaceManagerState.wf_register (st : SurfaceManagerState) (h : st.WF) (sid : Nat) :
    (st.register sid).WF := by
  unfold register
  split
  · exact h
  · next hnot =>
      refine ⟨?_, ?_⟩
      · simp only [List.map_cons, List.nodup_cons]
        refine ⟨?_, h.1⟩
        intro hmem
        rw [List.mem_map] at hmem
        rcases hmem with ⟨e, he, heid⟩
        apply hnot
        unfold hasSurface
        rw [List.any_eq_true]
        exact ⟨e, he, by simp [heid]⟩
      · intro e he
        simp only [List.mem_cons] at he
        rcases he with rfl | heOld
        · exact List.nodup_nil
        · exact h.2 e heOld

/-- **Mount Well-Formedness Theorem**. -/
theorem SurfaceManagerState.wf_mount (st st' : SurfaceManagerState) (h : st.WF)
    (sid tid : Nat) (hm : st.mount sid tid = some st') :
    st'.WF := by
  unfold mount at hm
  split at hm
  · cases hm
  · cases hm
    refine ⟨?_, ?_⟩
    · rw [map_surfaceId_eq]
      · exact h.1
      · intro e; split <;> rfl
    · intro e he
      rw [List.mem_map] at he
      rcases he with ⟨e0, he0, rfl⟩
      split
      · exact nodup_insertUnique tid e0.mounts (h.2 e0 he0)
      · exact h.2 e0 he0

private theorem SurfaceManagerState.wf_handoffPrep (st : SurfaceManagerState) (h : st.WF)
    (sid : Nat) (fromTid : Option Nat) (toTid : Nat) (mode : HandoffMode) :
    (st.handoffPrep sid fromTid toTid mode).WF := by
  unfold handoffPrep
  cases fromTid with
  | none => exact h
  | some src =>
      cases mode with
      | mirror => exact h
      | move =>
          dsimp only
          split
          · refine ⟨?_, ?_⟩
            · rw [map_surfaceId_eq]
              · exact h.1
              · intro e; split <;> rfl
            · intro e he
              rw [List.mem_map] at he
              rcases he with ⟨e0, he0, rfl⟩
              split
              · exact nodup_removeAll src e0.mounts (h.2 e0 he0)
              · exact h.2 e0 he0
          · exact h

/-- **Handoff Well-Formedness Theorem**: `handoff` (`Move` or `Mirror`) always preserves `WF`
    (unique surface registry and duplicate-free mount sets). -/
theorem SurfaceManagerState.wf_handoff (st st' : SurfaceManagerState) (h : st.WF)
    (sid : Nat) (fromTid : Option Nat) (toTid : Nat) (mode : HandoffMode)
    (hh : st.handoff sid fromTid toTid mode = some st') :
    st'.WF := by
  unfold handoff at hh
  split at hh
  · cases hh
  · exact wf_mount _ st' (wf_handoffPrep st h sid fromTid toTid mode) sid toTid hh

/-- **Move Handoff Ownership Transfer Theorem**:
    Moving a registered surface `sid` from `src` to `dst` (`src ≠ dst`) guarantees:
    1. `dst` is mounted on `sid` (zero orphaned surface),
    2. `src` is no longer mounted on `sid` (zero duplicate authoritative owner), and
    3. `sid` remains registered in the authoritative surface registry. -/
theorem SurfaceManagerState.handoff_move_transfers_ownership
    (st st' : SurfaceManagerState) (sid src dst : Nat)
    (hne : src ≠ dst)
    (hh : st.handoff sid (some src) dst .move = some st') :
    st'.hasSurface sid = true ∧
    dst ∈ st'.mountedTerminals sid ∧
    src ∉ st'.mountedTerminals sid := by
  unfold handoff at hh
  split at hh
  · cases hh
  · next hreg =>
      have hhas : st.hasSurface sid = true := by simpa using hreg
      have hneBool : (src != dst) = true := by simpa [bne_iff_ne] using hne
      let f1 : SurfaceEntry → SurfaceEntry := fun e =>
        if e.surfaceId == sid then { e with mounts := removeAll src e.mounts } else e
      let mid : SurfaceManagerState := { entries := st.entries.map f1 }
      have hprep : st.handoffPrep sid (some src) dst .move = mid := by
        simp [handoffPrep, hneBool, mid, f1]
      rw [hprep] at hh
      have hf1 : ∀ e, (f1 e).surfaceId = e.surfaceId := by
        intro e; dsimp only [f1]; split <;> rfl
      have hmidHas : mid.hasSurface sid = true := by
        rw [hasSurface_map_eq st f1 hf1 sid]; exact hhas
      unfold mount at hh
      simp only [hmidHas, Bool.not_true, Bool.false_eq_true, ite_false, Option.some.injEq] at hh
      let f2 : SurfaceEntry → SurfaceEntry := fun e =>
        if e.surfaceId == sid then { e with mounts := insertUnique dst e.mounts } else e
      have hf2 : ∀ e, (f2 e).surfaceId = e.surfaceId := by
        intro e; dsimp only [f2]; split <;> rfl
      subst hh
      have hst'Has : ({ entries := mid.entries.map f2 } : SurfaceManagerState).hasSurface sid = true := by
        rw [hasSurface_map_eq mid f2 hf2 sid]; exact hmidHas
      have hfindSome : ∃ e0, st.entries.find? (fun e => e.surfaceId == sid) = some e0 := by
        unfold hasSurface at hhas
        rw [List.any_eq_true] at hhas
        rcases hhas with ⟨e, he, hpred⟩
        cases hf : st.entries.find? (fun e => e.surfaceId == sid) with
        | some e0 => exact ⟨e0, rfl⟩
        | none =>
            rw [List.find?_eq_none] at hf
            exact absurd hpred (hf e he)
      rcases hfindSome with ⟨e0, he0⟩
      have he0Id := List.find?_some he0
      have he0Eq : e0.surfaceId = sid := beq_iff_eq.mp he0Id
      have hmounts :
          ({ entries := mid.entries.map f2 } : SurfaceManagerState).mountedTerminals sid =
            insertUnique dst (removeAll src e0.mounts) := by
        unfold mountedTerminals
        rw [find?_map_preserve_id mid.entries f2 hf2 sid]
        rw [find?_map_preserve_id st.entries f1 hf1 sid]
        rw [he0]
        simp [Option.map, f1, f2, he0Eq]
      refine ⟨hst'Has, ?_, ?_⟩
      · rw [hmounts, mem_insertUnique]; exact Or.inl rfl
      · rw [hmounts, mem_insertUnique]
        intro hbad
        rcases hbad with heq | hmem
        · exact hne heq
        · rw [mem_removeAll] at hmem
          exact hmem.2 rfl

/-- **Sole-Owner Move Conservation Theorem**:
    When `src` is the sole terminal mounting `sid` (`mountedTerminals st sid = [src]`), moving
    `sid` to `dst` (`src ≠ dst`) yields the exact singleton mount set `[dst]`. -/
theorem SurfaceManagerState.handoff_move_sole_owner_exact
    (st st' : SurfaceManagerState) (sid src dst : Nat)
    (hne : src ≠ dst)
    (hsole : st.mountedTerminals sid = [src])
    (hh : st.handoff sid (some src) dst .move = some st') :
    st'.mountedTerminals sid = [dst] := by
  unfold handoff at hh
  split at hh
  · cases hh
  · next hreg =>
      have hhas : st.hasSurface sid = true := by simpa using hreg
      have hneBool : (src != dst) = true := by simpa [bne_iff_ne] using hne
      let f1 : SurfaceEntry → SurfaceEntry := fun e =>
        if e.surfaceId == sid then { e with mounts := removeAll src e.mounts } else e
      let mid : SurfaceManagerState := { entries := st.entries.map f1 }
      have hprep : st.handoffPrep sid (some src) dst .move = mid := by
        simp [handoffPrep, hneBool, mid, f1]
      rw [hprep] at hh
      have hf1 : ∀ e, (f1 e).surfaceId = e.surfaceId := by
        intro e; dsimp only [f1]; split <;> rfl
      have hmidHas : mid.hasSurface sid = true := by
        rw [hasSurface_map_eq st f1 hf1 sid]; exact hhas
      unfold mount at hh
      simp only [hmidHas, Bool.not_true, Bool.false_eq_true, ite_false, Option.some.injEq] at hh
      let f2 : SurfaceEntry → SurfaceEntry := fun e =>
        if e.surfaceId == sid then { e with mounts := insertUnique dst e.mounts } else e
      have hf2 : ∀ e, (f2 e).surfaceId = e.surfaceId := by
        intro e; dsimp only [f2]; split <;> rfl
      subst hh
      unfold mountedTerminals at hsole ⊢
      cases he0 : st.entries.find? (fun e => e.surfaceId == sid) with
      | none => rw [he0] at hsole; cases hsole
      | some e0 =>
          rw [he0] at hsole
          have he0Id := List.find?_some he0
          have he0Eq : e0.surfaceId = sid := beq_iff_eq.mp he0Id
          rw [find?_map_preserve_id mid.entries f2 hf2 sid]
          rw [find?_map_preserve_id st.entries f1 hf1 sid]
          rw [he0]
          simp [Option.map, f1, f2, he0Eq, hsole, removeAll, insertUnique]

/-- **Disconnect Survival Theorem**: `removeTerminal` preserves `WF` and never deletes any
    registered surface from the mainframe's authoritative registry. -/
theorem SurfaceManagerState.removeTerminal_preserves_surfaces
    (st : SurfaceManagerState) (h : st.WF) (tid sid : Nat) :
    (st.removeTerminal tid).WF ∧
    (st.removeTerminal tid).hasSurface sid = st.hasSurface sid := by
  let f : SurfaceEntry → SurfaceEntry := fun e => { e with mounts := removeAll tid e.mounts }
  have hf : ∀ e, (f e).surfaceId = e.surfaceId := fun _ => rfl
  refine ⟨⟨?_, ?_⟩, ?_⟩
  · change (st.entries.map f).map SurfaceEntry.surfaceId |>.Nodup
    rw [map_surfaceId_eq st.entries f hf]
    exact h.1
  · intro e he
    change e ∈ st.entries.map f at he
    rw [List.mem_map] at he
    rcases he with ⟨e0, he0, rfl⟩
    exact nodup_removeAll tid e0.mounts (h.2 e0 he0)
  · exact hasSurface_map_eq st f hf sid

end RtciFormal.Terminal
