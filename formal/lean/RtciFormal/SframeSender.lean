/-!
# Formal Verification of RFC 9605 SFrame Sender-Side Nonce-Reuse Impossibility (`rtci-sframe`)

Machine-checked Lean 4 proofs (zero `sorry`, zero custom axioms) of the sender-side
nonce uniqueness, counter exhaustion ceiling, key-ratchet separation, and multi-sender
isolation invariants in `rtci-sframe/src/context.rs` and `rtci-sframe/src/sender_key.rs`:

1. **Strict Counter Monotonicity & `2^48 - 1` Exhaustion Guard (`sender_ctr_strictly_monotonic`)**:
   - Every successful `encryptFrame` strictly increments `ctr` by `1` while keeping
     `ctr < 2^48`.
   - When `ctr = 2^48 - 1`, `encryptFrame` fails cleanly (`none`), preventing wraparound
     or AEAD nonce reuse.
2. **Same-Key Nonce-Reuse Impossibility (`no_nonce_reuse_same_key`)**:
   - Across any finite trace of encryptions under the same `(kid, key)`, emitted `(kid, ctr)`
     pairs are strictly increasing in `ctr` and duplicate-free (`Nodup`): two distinct
     encryptions NEVER emit the same `(kid, ctr)`.
3. **Key-Ratchet & Epoch Uniqueness (`ratchet_preserves_key_ctr_uniqueness`)**:
   - `ratchetKey` strictly increments `gen` (producing a fresh `kid = (senderId, epoch, gen)`)
     and resets `ctr := 0`; `advanceEpoch` strictly increments `epoch` and resets
     `gen := 0, ctr := 0`.
   - Even though `ctr` resets to `0` on a new ratchet step or epoch, every emitted
     `(senderId, epoch, gen, ctr)` tuple strictly increases in lexicographic order across
     ANY arbitrary trace mixing `encryptFrame`, `ratchetKey`, and `advanceEpoch` — so NO
     `(senderId, epoch, gen, ctr)` tuple can EVER be repeated!
4. **Multi-Sender Group Nonce Disjointness (`multi_sender_nonce_disjointness`)**:
   - In a multi-sender group where each sender owns a distinct `senderId` embedded in
     `kid = (senderId, epoch, gen)`, two distinct senders can NEVER emit colliding
     `(kid, ctr)` nonces.
-/

namespace RtciFormal.SframeSender

/-! ## 1. Key Identifier (`kid`), Sender State & Exhaustion Ceiling -/

/-- RFC 9605 sender counter exhaustion ceiling: `ctr` ranges over `0 .. 2^48 - 1`,
    and `encryptFrame` fails once `ctr = 2^48 - 1`. -/
def maxSFrameCtr : Nat := (1 <<< 48) - 1

/-- Structured SFrame Key Identifier embedding `(senderId, epoch, gen)` (RFC 9605 §5.1). -/
structure KeyId where
  senderId : Nat
  epoch    : Nat
  gen      : Nat
  deriving DecidableEq, Repr

/-- Full cryptographic nonce/key identity emitted per encrypted frame. -/
structure EmittedNonce where
  kid : KeyId
  ctr : Nat
  deriving DecidableEq, Repr

/-- Per-sender SFrame encryption state. -/
structure SFrameSenderState where
  senderId : Nat
  epoch    : Nat
  gen      : Nat
  ctr      : Nat
  deriving DecidableEq, Repr

/-- Current `KeyId` derived from `(senderId, epoch, gen)`. -/
def SFrameSenderState.kid (s : SFrameSenderState) : KeyId :=
  { senderId := s.senderId, epoch := s.epoch, gen := s.gen }

/-- Well-formedness invariant: `ctr < 2^48` (equivalently `ctr ≤ maxSFrameCtr`). -/
def SFrameSenderState.WF (s : SFrameSenderState) : Prop :=
  s.ctr ≤ maxSFrameCtr

/-- Initializes a fresh sender at `(epoch = 0, gen = 0, ctr = 0)`. -/
def SFrameSenderState.init (senderId : Nat) : SFrameSenderState :=
  { senderId, epoch := 0, gen := 0, ctr := 0 }

theorem SFrameSenderState.wf_init (senderId : Nat) :
    (SFrameSenderState.init senderId).WF := by
  unfold WF init maxSFrameCtr
  dsimp only
  omega

/-! ## 2. Sender Operations: Encrypt, Ratchet Key, Advance Epoch -/

/-- Encrypts a single frame under the sender's active `(kid, key)`.
    Fails (`none`) when `ctr ≥ maxSFrameCtr` (i.e. `ctr = 2^48 - 1` exhaustion guard);
    otherwise emits `(s.kid, s.ctr)` and advances `ctr := s.ctr + 1`. -/
def SFrameSenderState.encryptFrame (s : SFrameSenderState) :
    Option (SFrameSenderState × EmittedNonce) :=
  if s.ctr < maxSFrameCtr then
    let emitted : EmittedNonce := { kid := s.kid, ctr := s.ctr }
    some ({ s with ctr := s.ctr + 1 }, emitted)
  else
    none

/-- Advances the RFC 9605 §5.1 sender-key ratchet: increments `gen`, yields a fresh
    `kid = (senderId, epoch, gen + 1)`, and resets `ctr := 0`. -/
def SFrameSenderState.ratchetKey (s : SFrameSenderState) : SFrameSenderState :=
  { s with gen := s.gen + 1, ctr := 0 }

/-- Advances to the next group epoch (e.g., MLS epoch transition): increments `epoch`
    and resets `gen := 0, ctr := 0`. -/
def SFrameSenderState.advanceEpoch (s : SFrameSenderState) : SFrameSenderState :=
  { s with epoch := s.epoch + 1, gen := 0, ctr := 0 }

/-- **Headline Theorem 1 (`sender_ctr_strictly_monotonic`)**:
    1. Every successful `encryptFrame` strictly increments `ctr` (`s'.ctr = s.ctr + 1`),
       preserves `WF` (`s'.ctr < 2^48`), and emits `(s.kid, s.ctr)`.
    2. When `s.ctr = 2^48 - 1` (`maxSFrameCtr`), `encryptFrame` strictly fails (`none`). -/
theorem sender_ctr_strictly_monotonic (s : SFrameSenderState) :
    (∀ s' emitted,
      s.encryptFrame = some (s', emitted) →
      s'.ctr = s.ctr + 1 ∧
      s.ctr < s'.ctr ∧
      s'.ctr ≤ maxSFrameCtr ∧
      s'.kid = s.kid ∧
      emitted = { kid := s.kid, ctr := s.ctr }) ∧
    (s.ctr = maxSFrameCtr → s.encryptFrame = none) := by
  constructor
  · intro s' emitted henc
    unfold SFrameSenderState.encryptFrame at henc
    by_cases hlt : s.ctr < maxSFrameCtr
    · simp only [hlt, ↓reduceIte, Option.some.injEq, Prod.mk.injEq] at henc
      rcases henc with ⟨rfl, rfl⟩
      refine ⟨rfl, by dsimp only; omega, by dsimp only; omega, rfl, rfl⟩
    · simp [hlt] at henc
  · intro hexh
    unfold SFrameSenderState.encryptFrame
    simp [hexh]

/-! ## 3. Lexicographic Order on `(epoch, gen, ctr)` & Full Trace Nonce Uniqueness -/

/-- Strict lexicographic order on `(epoch, gen, ctr)` for a fixed sender. -/
def NonceLt (a b : EmittedNonce) : Prop :=
  a.kid.senderId = b.kid.senderId ∧
  (a.kid.epoch < b.kid.epoch ∨
   (a.kid.epoch = b.kid.epoch ∧ a.kid.gen < b.kid.gen) ∨
   (a.kid.epoch = b.kid.epoch ∧ a.kid.gen = b.kid.gen ∧ a.ctr < b.ctr))

private theorem NonceLt.irrefl (a : EmittedNonce) : ¬ NonceLt a a := by
  unfold NonceLt
  omega

private theorem NonceLt.ne {a b : EmittedNonce} (h : NonceLt a b) : a ≠ b := by
  intro heq
  rw [heq] at h
  exact NonceLt.irrefl b h

private theorem NonceLt.trans {a b c : EmittedNonce}
    (hab : NonceLt a b) (hbc : NonceLt b c) : NonceLt a c := by
  unfold NonceLt at *
  refine ⟨Eq.trans hab.1 hbc.1, ?_⟩
  rcases hab.2 with h1 | ⟨h1, h2⟩ | ⟨h1, h2, h3⟩ <;>
  rcases hbc.2 with g1 | ⟨g1, g2⟩ | ⟨g1, g2, g3⟩ <;>
  omega

/-- Compare an emitted nonce strictly below a sender's current cursor `(epoch, gen, ctr)`. -/
def BelowState (n : EmittedNonce) (s : SFrameSenderState) : Prop :=
  NonceLt n { kid := s.kid, ctr := s.ctr }

/-- Compare two sender states lexicographically (`≤`). -/
def StateLe (s1 s2 : SFrameSenderState) : Prop :=
  s1.senderId = s2.senderId ∧
  (s1.epoch < s2.epoch ∨
   (s1.epoch = s2.epoch ∧ s1.gen < s2.gen) ∨
   (s1.epoch = s2.epoch ∧ s1.gen = s2.gen ∧ s1.ctr ≤ s2.ctr))

private theorem stateLe_refl (s : SFrameSenderState) : StateLe s s :=
  ⟨rfl, Or.inr (Or.inr ⟨rfl, rfl, Nat.le_refl _⟩)⟩

private theorem stateLe_trans {a b c : SFrameSenderState}
    (hab : StateLe a b) (hbc : StateLe b c) : StateLe a c := by
  unfold StateLe at *
  refine ⟨Eq.trans hab.1 hbc.1, ?_⟩
  rcases hab.2 with h1 | ⟨h1, h2⟩ | ⟨h1, h2, h3⟩ <;>
  rcases hbc.2 with g1 | ⟨g1, g2⟩ | ⟨g1, g2, g3⟩ <;>
  omega

private theorem nonceLt_of_stateLe {n : EmittedNonce} {s1 s2 : SFrameSenderState}
    (h1 : StateLe s1 s2) (h2 : NonceLt { kid := s2.kid, ctr := s2.ctr } n) :
    NonceLt { kid := s1.kid, ctr := s1.ctr } n := by
  unfold StateLe NonceLt SFrameSenderState.kid at *
  dsimp only at *
  refine ⟨Eq.trans h1.1 h2.1, ?_⟩
  rcases h1.2 with a1 | ⟨a1, a2⟩ | ⟨a1, a2, a3⟩ <;>
  rcases h2.2 with b1 | ⟨b1, b2⟩ | ⟨b1, b2, b3⟩ <;>
  omega

private theorem belowState_of_stateLe {n : EmittedNonce} {s1 s2 : SFrameSenderState}
    (hb : BelowState n s1) (hle : StateLe s1 s2) : BelowState n s2 := by
  unfold BelowState NonceLt StateLe SFrameSenderState.kid at *
  dsimp only at *
  refine ⟨Eq.trans hb.1 hle.1, ?_⟩
  rcases hb.2 with a1 | ⟨a1, a2⟩ | ⟨a1, a2, a3⟩ <;>
  rcases hle.2 with b1 | ⟨b1, b2⟩ | ⟨b1, b2, b3⟩ <;>
  omega

/-! ## 4. Same-Key Trace & Mixed Ratchet/Epoch Trace -/

/-- Executes `n` consecutive `encryptFrame` calls under the same `(kid, key)`,
    recording all emitted `(kid, ctr)` pairs. -/
def SFrameSenderState.encryptMany (s : SFrameSenderState) :
    Nat → SFrameSenderState × List EmittedNonce
  | 0 => (s, [])
  | k + 1 =>
      match s.encryptFrame with
      | none => (s, [])
      | some (s1, emitted) =>
          let (sFinal, rest) := s1.encryptMany k
          (sFinal, emitted :: rest)

private theorem encryptMany_all_gt (s : SFrameSenderState) (k : Nat) :
    ∀ x ∈ (s.encryptMany k).2, x.kid = s.kid ∧ s.ctr ≤ x.ctr := by
  induction k generalizing s with
  | zero =>
      intro x hx; cases hx
  | succ k ih =>
      simp only [SFrameSenderState.encryptMany]
      cases henc : s.encryptFrame with
      | none =>
          intro x hx; cases hx
      | some p =>
          rcases p with ⟨s1, em⟩
          have hmono := (sender_ctr_strictly_monotonic s).1 s1 em henc
          rcases hmono with ⟨hctr, _, _, hkid, hem⟩
          intro x hx
          simp only [List.mem_cons] at hx
          rcases hx with rfl | htail
          · rw [hem]; exact ⟨rfl, Nat.le_refl _⟩
          · have hrec := ih s1 x htail
            rw [hkid, hctr] at hrec
            exact ⟨hrec.1, by omega⟩

private theorem nodup_getElem_inj {α : Type} :
    ∀ {l : List α}, l.Nodup →
      ∀ (i j : Nat) (hi : i < l.length) (hj : j < l.length),
        l[i]'hi = l[j]'hj → i = j
  | [], _, i, _, hi, _, _ => absurd hi (Nat.not_lt_zero i)
  | hd :: tl, hnd, 0, 0, _, _, _ => rfl
  | hd :: tl, hnd, 0, j + 1, _, hj, heq => by
      rw [List.nodup_cons] at hnd
      simp only [List.getElem_cons_zero, List.getElem_cons_succ] at heq
      have hmem : hd ∈ tl := heq ▸ List.getElem_mem (Nat.lt_of_succ_lt_succ hj)
      exact absurd hmem hnd.1
  | hd :: tl, hnd, i + 1, 0, hi, _, heq => by
      rw [List.nodup_cons] at hnd
      simp only [List.getElem_cons_zero, List.getElem_cons_succ] at heq
      have hmem : hd ∈ tl := heq.symm ▸ List.getElem_mem (Nat.lt_of_succ_lt_succ hi)
      exact absurd hmem hnd.1
  | hd :: tl, hnd, i + 1, j + 1, hi, hj, heq => by
      rw [List.nodup_cons] at hnd
      simp only [List.getElem_cons_succ] at heq
      exact congrArg Nat.succ (nodup_getElem_inj hnd.2 i j _ _ heq)

/-- **Headline Theorem 2 (`no_nonce_reuse_same_key`)**:
    Across ANY finite sequence of encryptions under the same `(kid, key)`, no two
    distinct encryptions ever emit the same `(kid, ctr)`:
    1. The emitted nonce list is duplicate-free (`Nodup`).
    2. For any two distinct indices `i ≠ j` in the emitted list, `emitted[i] ≠ emitted[j]`. -/
theorem no_nonce_reuse_same_key (s : SFrameSenderState) (k : Nat) :
    (s.encryptMany k).2.Nodup ∧
    ∀ (i j : Nat) (hi : i < (s.encryptMany k).2.length) (hj : j < (s.encryptMany k).2.length),
      i ≠ j → (s.encryptMany k).2[i]'hi ≠ (s.encryptMany k).2[j]'hj := by
  have hnodup : (s.encryptMany k).2.Nodup := by
    induction k generalizing s with
    | zero => exact List.nodup_nil
    | succ k ih =>
        simp only [SFrameSenderState.encryptMany]
        cases henc : s.encryptFrame with
        | none => exact List.nodup_nil
        | some p =>
            rcases p with ⟨s1, em⟩
            have hmono := (sender_ctr_strictly_monotonic s).1 s1 em henc
            rcases hmono with ⟨hctr, _, _, _, hem⟩
            rw [List.nodup_cons]
            refine ⟨?_, ih s1⟩
            intro hmem
            have hge := (encryptMany_all_gt s1 k em hmem).2
            rw [hem, hctr] at hge
            dsimp only at hge
            omega
  refine ⟨hnodup, ?_⟩
  intro i j hi hj hne heq
  exact hne (nodup_getElem_inj hnodup i j hi hj heq)

/-- Operations a sender may perform across its entire session lifetime. -/
inductive SenderOp where
  | encryptFrame
  | ratchetKey
  | advanceEpoch
  deriving DecidableEq, Repr

/-- Executes an arbitrary sequence of `encryptFrame`, `ratchetKey`, and `advanceEpoch`
    operations, returning the final sender state and every emitted `(kid, ctr)` nonce. -/
def SFrameSenderState.runOps (s : SFrameSenderState) :
    List SenderOp → SFrameSenderState × List EmittedNonce
  | [] => (s, [])
  | op :: rest =>
      match op with
      | .encryptFrame =>
          match s.encryptFrame with
          | none => s.runOps rest
          | some (s1, em) =>
              let (sFinal, tail) := s1.runOps rest
              (sFinal, em :: tail)
      | .ratchetKey =>
          s.ratchetKey.runOps rest
      | .advanceEpoch =>
          s.advanceEpoch.runOps rest

private theorem runOps_all_ge_cursor (s : SFrameSenderState) (ops : List SenderOp) :
    ∀ x ∈ (s.runOps ops).2,
      x = { kid := s.kid, ctr := s.ctr } ∨ NonceLt { kid := s.kid, ctr := s.ctr } x := by
  induction ops generalizing s with
  | nil =>
      intro x hx; cases hx
  | cons op rest ih =>
      simp only [SFrameSenderState.runOps]
      cases op with
      | encryptFrame =>
          cases henc : s.encryptFrame with
          | none =>
              exact ih s
          | some p =>
              rcases p with ⟨s1, em⟩
              have hmono := (sender_ctr_strictly_monotonic s).1 s1 em henc
              rcases hmono with ⟨hctr, _, _, hkid, hem⟩
              have hltStep : NonceLt { kid := s.kid, ctr := s.ctr } { kid := s1.kid, ctr := s1.ctr } := by
                unfold NonceLt SFrameSenderState.kid at *
                have hsid : s1.senderId = s.senderId := congrArg KeyId.senderId hkid
                have hep : s1.epoch = s.epoch := congrArg KeyId.epoch hkid
                have hgen : s1.gen = s.gen := congrArg KeyId.gen hkid
                refine ⟨hsid.symm, Or.inr (Or.inr ⟨hep.symm, hgen.symm, by omega⟩)⟩
              intro x hx
              simp only [List.mem_cons] at hx
              rcases hx with rfl | htail
              · exact Or.inl hem
              · rcases ih s1 x htail with rfl | hlt
                · exact Or.inr hltStep
                · exact Or.inr (NonceLt.trans hltStep hlt)
      | ratchetKey =>
          have hltRat : NonceLt { kid := s.kid, ctr := s.ctr }
              { kid := s.ratchetKey.kid, ctr := s.ratchetKey.ctr } := by
            unfold NonceLt SFrameSenderState.ratchetKey SFrameSenderState.kid
            dsimp only
            exact ⟨rfl, Or.inr (Or.inl ⟨rfl, by omega⟩)⟩
          intro x hx
          rcases ih s.ratchetKey x hx with rfl | hlt
          · exact Or.inr hltRat
          · exact Or.inr (NonceLt.trans hltRat hlt)
      | advanceEpoch =>
          have hltEp : NonceLt { kid := s.kid, ctr := s.ctr }
              { kid := s.advanceEpoch.kid, ctr := s.advanceEpoch.ctr } := by
            unfold NonceLt SFrameSenderState.advanceEpoch SFrameSenderState.kid
            dsimp only
            exact ⟨rfl, Or.inl (by omega)⟩
          intro x hx
          rcases ih s.advanceEpoch x hx with rfl | hlt
          · exact Or.inr hltEp
          · exact Or.inr (NonceLt.trans hltEp hlt)

/-- **Headline Theorem 3 (`ratchet_preserves_key_ctr_uniqueness`)**:
    Advancing the key ratchet (`ratchetKey`) strictly increments `gen` (yielding a fresh
    `kid = (senderId, epoch, gen + 1)`), and advancing the epoch (`advanceEpoch`) strictly
    increments `epoch`. Consequently, across ANY arbitrary trace mixing `encryptFrame`,
    `ratchetKey`, and `advanceEpoch`, even though `ctr` resets to `0` on every ratchet/epoch:
    1. Every emitted `(senderId, epoch, gen, ctr)` tuple is globally unique (`Nodup`).
    2. For any two distinct emitted positions `i ≠ j`, `emitted[i] ≠ emitted[j]`. -/
theorem ratchet_preserves_key_ctr_uniqueness (s : SFrameSenderState) (ops : List SenderOp) :
    (s.runOps ops).2.Nodup ∧
    ∀ (i j : Nat) (hi : i < (s.runOps ops).2.length) (hj : j < (s.runOps ops).2.length),
      i ≠ j → (s.runOps ops).2[i]'hi ≠ (s.runOps ops).2[j]'hj := by
  have hnodup : (s.runOps ops).2.Nodup := by
    induction ops generalizing s with
    | nil => exact List.nodup_nil
    | cons op rest ih =>
        simp only [SFrameSenderState.runOps]
        cases op with
        | encryptFrame =>
            cases henc : s.encryptFrame with
            | none => exact ih s
            | some p =>
                rcases p with ⟨s1, em⟩
                have hmono := (sender_ctr_strictly_monotonic s).1 s1 em henc
                rcases hmono with ⟨hctr, _, _, hkid, hem⟩
                rw [List.nodup_cons]
                refine ⟨?_, ih s1⟩
                intro hmem
                have hge := runOps_all_ge_cursor s1 rest em hmem
                have hltStep : NonceLt em { kid := s1.kid, ctr := s1.ctr } := by
                  rw [hem]
                  unfold NonceLt SFrameSenderState.kid at *
                  have hsid : s1.senderId = s.senderId := congrArg KeyId.senderId hkid
                  have hep : s1.epoch = s.epoch := congrArg KeyId.epoch hkid
                  have hgen : s1.gen = s.gen := congrArg KeyId.gen hkid
                  exact ⟨hsid.symm, Or.inr (Or.inr ⟨hep.symm, hgen.symm, by omega⟩)⟩
                rcases hge with heq | hltBack
                · rw [heq] at hltStep
                  exact NonceLt.irrefl _ hltStep
                · exact NonceLt.irrefl _ (NonceLt.trans hltStep hltBack)
        | ratchetKey => exact ih s.ratchetKey
        | advanceEpoch => exact ih s.advanceEpoch
  refine ⟨hnodup, ?_⟩
  intro i j hi hj hne heq
  exact hne (nodup_getElem_inj hnodup i j hi hj heq)

/-! ## 5. Multi-Sender Group Nonce Disjointness -/

private theorem runOps_preserves_senderId (s : SFrameSenderState) (ops : List SenderOp) :
    ∀ x ∈ (s.runOps ops).2, x.kid.senderId = s.senderId := by
  intro x hx
  rcases runOps_all_ge_cursor s ops x hx with rfl | hlt
  · rfl
  · exact hlt.1.symm

/-- **Headline Theorem 4 (`multi_sender_nonce_disjointness`)**:
    In a multi-sender SFrame group where distinct senders hold distinct `senderId`s
    (`s1.senderId ≠ s2.senderId`), NO nonce emitted by `s1` across any trace `ops1`
    can EVER collide with ANY nonce emitted by `s2` across any trace `ops2`. -/
theorem multi_sender_nonce_disjointness (s1 s2 : SFrameSenderState)
    (hdistinct : s1.senderId ≠ s2.senderId)
    (ops1 ops2 : List SenderOp) (n1 n2 : EmittedNonce)
    (h1 : n1 ∈ (s1.runOps ops1).2) (h2 : n2 ∈ (s2.runOps ops2).2) :
    n1 ≠ n2 := by
  intro heq
  have hid1 := runOps_preserves_senderId s1 ops1 n1 h1
  have hid2 := runOps_preserves_senderId s2 ops2 n2 h2
  rw [heq] at hid1
  exact hdistinct (hid1.symm.trans hid2)

end RtciFormal.SframeSender
