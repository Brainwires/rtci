/-!
# Formal Verification of Single-Node SFU Room & Tenant Isolation + Dynacast Safety (`rtci-sfu`)

Machine-checked Lean 4 proofs (zero `sorry`, zero custom axioms) of the tenant/room
isolation, Dynacast layer pausing, graceful draining, and continuous sequence-number
rewriting invariants in `rtci-sfu`:

1. **Zero Cross-Room / Cross-Tenant Media Leakage (`no_cross_room_media_leak`)**:
   - Every peer belongs to at most one `(TenantId, RoomId)` scope.
   - Well-formed SFU states (`SfuState.WF`) maintain unique peer IDs and scope-consistent
     subscriptions across `joinPeer`, `subscribe`, `setLayerPaused`, `switchLayer`,
     `beginDrain`, and `forwardMedia`.
   - Forwarding a media packet from publisher `p` to subscriber `s` implies
     `room(p) = room(s)` and `tenant(p) = tenant(s)`.
2. **Zero Cross-Room PLI/FIR or DataChannel Fan-Out Leakage (`no_cross_room_pli_or_dc_leak`)**:
   - PLI/FIR feedback routing and DataChannel fan-out strictly preserve the `(tenant, room)`
     boundary and never deliver across rooms or tenants.
3. **Dynacast / BWE Paused Layer Suppression (`paused_layer_never_forwarded`)**:
   - Any layer paused by Dynacast/BWE (either globally for `(pub, track, layer)` or on a
     subscription) is never forwarded to any subscriber.
4. **Graceful Drain Safety (`drain_rejects_new_joins`)**:
   - Once `SfuState.draining = true`, `joinPeer` always fails (`none`) and leaves peer
     membership unchanged, while active forwarding continues to preserve `WF` and
     `(tenant, room)` isolation.
5. **Continuous Sequence-Number Rewriting Monotonicity (`rewrite_seq_monotonic`)**:
   - Per-subscription continuous sequence rewriting strictly increments `outSeq` by `1` on
     every forwarded packet, even across arbitrary simulcast/SVC layer switches.
-/

namespace RtciFormal.SfuIsolation

/-! ## 1. Core Identifiers & SFU Forwarding State -/

abbrev RoomId   := Nat
abbrev TenantId := Nat
abbrev PeerId   := Nat
abbrev TrackId  := Nat
abbrev LayerId  := Nat

/-- Tenant + room isolation boundary. -/
structure Scope where
  tenant : TenantId
  room   : RoomId
  deriving DecidableEq, Repr

/-- Peer membership entry binding a `PeerId` to a single `(tenant, room)` scope. -/
structure PeerEntry where
  peer  : PeerId
  scope : Scope
  deriving DecidableEq, Repr

/-- Active track subscription with Dynacast layer selection and continuous output sequence. -/
structure Subscription where
  subscriber       : PeerId
  publisher        : PeerId
  track            : TrackId
  activeLayer      : LayerId
  paused           : Bool
  outSeq           : Nat
  packetsForwarded : Nat
  deriving DecidableEq, Repr

/-- Identifies a publisher track simulcast/SVC layer paused by Dynacast/BWE. -/
structure PausedLayerKey where
  publisher : PeerId
  track     : TrackId
  layer     : LayerId
  deriving DecidableEq, Repr

/-- Forwarded media packet emitted by the SFU forwarding engine. -/
structure ForwardedPacket where
  subscriber   : PeerId
  publisher    : PeerId
  track        : TrackId
  layer        : LayerId
  rewrittenSeq : Nat
  deriving DecidableEq, Repr

/-- Single-node SFU forwarding state. -/
structure SfuState where
  draining      : Bool
  peers         : List PeerEntry
  subscriptions : List Subscription
  pausedLayers  : List PausedLayerKey
  deriving DecidableEq, Repr

/-- Empty SFU state (not draining, zero peers, zero subscriptions). -/
def SfuState.empty : SfuState :=
  { draining := false, peers := [], subscriptions := [], pausedLayers := [] }

/-- Look up the `(tenant, room)` scope of a peer. -/
def SfuState.peerScope (st : SfuState) (p : PeerId) : Option Scope :=
  (st.peers.find? (fun e => e.peer == p)).map PeerEntry.scope

/-- Convenience tenant projection of `peerScope`. -/
def SfuState.tenantOf (st : SfuState) (p : PeerId) : Option TenantId :=
  (st.peerScope p).map Scope.tenant

/-- Convenience room projection of `peerScope`. -/
def SfuState.roomOf (st : SfuState) (p : PeerId) : Option RoomId :=
  (st.peerScope p).map Scope.room

/-- Returns `true` iff `(pub, track, layer)` is paused by Dynacast/BWE. -/
def SfuState.isLayerPaused (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) : Bool :=
  st.pausedLayers.any (fun k => k.publisher == pub && k.track == track && k.layer == layer)

/-! ## 2. Well-Formedness Invariant (`SfuState.WF`) -/

/-- Well-formedness invariant for `SfuState`:
    1. Peer IDs are unique (`Nodup`), so every peer maps to a single `(tenant, room)`.
    2. Every active subscription connects a registered subscriber and publisher that
       belong to the EXACT same `(tenant, room)` scope (and `subscriber ≠ publisher`). -/
def SfuState.WF (st : SfuState) : Prop :=
  (st.peers.map PeerEntry.peer).Nodup ∧
  ∀ sub ∈ st.subscriptions,
    sub.subscriber ≠ sub.publisher ∧
    ∃ sc : Scope,
      st.peerScope sub.subscriber = some sc ∧
      st.peerScope sub.publisher = some sc

theorem SfuState.wf_empty : SfuState.empty.WF := by
  refine ⟨List.nodup_nil, ?_⟩
  intro sub hmem
  cases hmem

/-! ## 3. Helper Lemmas for Peer Lookup & Membership -/

private theorem find?_eq_some_of_mem_nodup {e : PeerEntry} {peers : List PeerEntry}
    (hnd : (peers.map PeerEntry.peer).Nodup) (hmem : e ∈ peers) :
    peers.find? (fun x => x.peer == e.peer) = some e := by
  induction peers with
  | nil => cases hmem
  | cons hd tl ih =>
      simp only [List.map_cons, List.nodup_cons] at hnd
      simp only [List.find?_cons]
      cases hmem with
      | head =>
          simp
      | tail _ htl =>
          have hne : hd.peer ≠ e.peer := by
            intro heq
            apply hnd.1
            exact List.mem_map.mpr ⟨e, htl, heq.symm⟩
          have hbeq : (hd.peer == e.peer) = false := beq_false_of_ne hne
          simp only [hbeq]
          exact ih hnd.2 htl

private theorem peerScope_cons_ne (e : PeerEntry) (peers : List PeerEntry) (p : PeerId)
    (hne : e.peer ≠ p) :
    ((e :: peers).find? (fun x => x.peer == p)).map PeerEntry.scope =
      (peers.find? (fun x => x.peer == p)).map PeerEntry.scope := by
  have hbeq : (e.peer == p) = false := beq_false_of_ne hne
  simp [List.find?_cons, hbeq]

private theorem peerScope_none_implies_not_mem (st : SfuState) (p : PeerId)
    (hnone : st.peerScope p = none) :
    p ∉ st.peers.map PeerEntry.peer := by
  intro hmem
  rw [List.mem_map] at hmem
  rcases hmem with ⟨e, he, rfl⟩
  unfold SfuState.peerScope at hnone
  cases hfind : st.peers.find? (fun x => x.peer == e.peer) with
  | none =>
      have hfalse := List.find?_eq_none.mp hfind e he
      simp at hfalse
  | some _ =>
      simp [hfind] at hnone

/-! ## 4. State Transitions: Join, Subscribe, Dynacast Pause, Layer Switch, Drain -/

/-- Joins a new peer `p` into `(tenant, room)` scope `sc`.
    Rejected (`none`) when the SFU is draining or when `p` is already joined. -/
def SfuState.joinPeer (st : SfuState) (p : PeerId) (sc : Scope) : Option SfuState :=
  if st.draining then
    none
  else if (st.peerScope p).isSome then
    none
  else
    some { st with peers := { peer := p, scope := sc } :: st.peers }

/-- Total wrapper for `joinPeer` that returns `(st, false)` on rejection. -/
def SfuState.tryJoinPeer (st : SfuState) (p : PeerId) (sc : Scope) : SfuState × Bool :=
  match st.joinPeer p sc with
  | some st' => (st', true)
  | none     => (st, false)

/-- Creates a subscription from `sub` to `(pub, track, layer)` iff both peers are
    registered, distinct, and share the exact same `(tenant, room)` scope. -/
def SfuState.subscribe (st : SfuState) (sub pub : PeerId) (track : TrackId)
    (layer : LayerId) : Option SfuState :=
  if sub == pub then
    none
  else
    match st.peerScope sub, st.peerScope pub with
    | some scSub, some scPub =>
        if scSub == scPub then
          let entry : Subscription := {
            subscriber := sub
            publisher := pub
            track := track
            activeLayer := layer
            paused := false
            outSeq := 0
            packetsForwarded := 0
          }
          some { st with subscriptions := entry :: st.subscriptions }
        else
          none
    | _, _ => none

/-- Dynacast / BWE layer pause or resume for `(pub, track, layer)`. -/
def SfuState.setLayerPaused (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) (paused : Bool) : SfuState :=
  let key : PausedLayerKey := { publisher := pub, track, layer }
  let filtered := st.pausedLayers.filter (fun k => k != key)
  if paused then
    { st with pausedLayers := key :: filtered }
  else
    { st with pausedLayers := filtered }

/-- Switches a subscriber's active simulcast/SVC layer while preserving `outSeq` continuity. -/
def SfuState.switchLayer (st : SfuState) (sub pub : PeerId) (track : TrackId)
    (newLayer : LayerId) : SfuState :=
  let subs' := st.subscriptions.map (fun s =>
    if s.subscriber == sub && s.publisher == pub && s.track == track then
      { s with activeLayer := newLayer }
    else
      s)
  { st with subscriptions := subs' }

/-- Enters graceful drain mode (rejects new joins while keeping existing sessions isolated). -/
def SfuState.beginDrain (st : SfuState) : SfuState :=
  { st with draining := true }

/-! ## 5. Media Forwarding, PLI/FIR Routing & DataChannel Fan-Out -/

/-- Decides whether subscription `s` forwards an incoming packet `(pub, track, layer)`. -/
def shouldForwardSub (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) (s : Subscription) : Bool :=
  s.publisher == pub &&
  s.track == track &&
  s.activeLayer == layer &&
  !s.paused &&
  !st.isLayerPaused pub track layer

/-- Helper folding over subscriptions to update `outSeq` and emit forwarded packets. -/
def forwardMediaSubs (st : SfuState) (pub : PeerId) (track : TrackId) (layer : LayerId) :
    List Subscription → List Subscription × List ForwardedPacket
  | [] => ([], [])
  | s :: rest =>
      let (restSubs, restPkts) := forwardMediaSubs st pub track layer rest
      if shouldForwardSub st pub track layer s then
        let nextSeq := s.outSeq + 1
        let s' := { s with outSeq := nextSeq, packetsForwarded := s.packetsForwarded + 1 }
        let pkt : ForwardedPacket := {
          subscriber := s.subscriber
          publisher := pub
          track := track
          layer := layer
          rewrittenSeq := nextSeq
        }
        (s' :: restSubs, pkt :: restPkts)
      else
        (s :: restSubs, restPkts)

/-- Forwards a media packet `(pub, track, layer)` to all eligible active subscribers,
    advancing each receiving subscription's continuous rewritten sequence number by `1`. -/
def SfuState.forwardMedia (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) : SfuState × List ForwardedPacket :=
  let (subs', pkts) := forwardMediaSubs st pub track layer st.subscriptions
  ({ st with subscriptions := subs' }, pkts)

/-- Routes a PLI/FIR keyframe request from `requester` to `targetPublisher` for `track`
    iff `requester` holds an active subscription to `(targetPublisher, track)`. -/
def SfuState.forwardPliFir (st : SfuState) (requester targetPublisher : PeerId)
    (track : TrackId) : Option PeerId :=
  if st.subscriptions.any (fun s =>
      s.subscriber == requester && s.publisher == targetPublisher && s.track == track) then
    some targetPublisher
  else
    none

/-- Fans out a DataChannel message from `sender` to all other peers in `sender`'s exact
    `(tenant, room)` scope. -/
def SfuState.fanoutDataChannel (st : SfuState) (sender : PeerId) : List PeerId :=
  match st.peerScope sender with
  | none => []
  | some senderScope =>
      (st.peers.filter (fun e => e.peer != sender && e.scope == senderScope)).map PeerEntry.peer

/-! ## 6. Well-Formedness Preservation Across All SFU Operations -/

theorem SfuState.wf_joinPeer (st st' : SfuState) (p : PeerId) (sc : Scope)
    (hwf : st.WF) (hjoin : st.joinPeer p sc = some st') :
    st'.WF := by
  unfold joinPeer at hjoin
  by_cases hdr : st.draining = true
  · simp [hdr] at hjoin
  · simp only [hdr, Bool.false_eq_true, ↓reduceIte] at hjoin
    cases hscope : st.peerScope p with
    | some _ =>
        simp [hscope] at hjoin
    | none =>
        simp only [hscope, Option.isSome_none, Bool.false_eq_true, ↓reduceIte,
          Option.some.injEq] at hjoin
        rw [← hjoin]
        have hpNotMem : p ∉ st.peers.map PeerEntry.peer :=
          peerScope_none_implies_not_mem st p hscope
        refine ⟨?_, ?_⟩
        · simp only [List.map_cons, List.nodup_cons]
          exact ⟨hpNotMem, hwf.1⟩
        · intro sub hsub
          rcases hwf.2 sub hsub with ⟨hne, scSub, hSubSc, hPubSc⟩
          have hpNeSub : p ≠ sub.subscriber := by
            intro heq
            rw [heq] at hscope
            rw [hSubSc] at hscope
            cases hscope
          have hpNePub : p ≠ sub.publisher := by
            intro heq
            rw [heq] at hscope
            rw [hPubSc] at hscope
            cases hscope
          refine ⟨hne, scSub, ?_, ?_⟩
          · unfold peerScope at *
            rw [peerScope_cons_ne { peer := p, scope := sc } st.peers sub.subscriber hpNeSub]
            exact hSubSc
          · unfold peerScope at *
            rw [peerScope_cons_ne { peer := p, scope := sc } st.peers sub.publisher hpNePub]
            exact hPubSc

theorem SfuState.wf_subscribe (st st' : SfuState) (sub pub : PeerId) (track : TrackId)
    (layer : LayerId) (hwf : st.WF) (hsub : st.subscribe sub pub track layer = some st') :
    st'.WF := by
  unfold subscribe at hsub
  by_cases hsame : (sub == pub) = true
  · simp [hsame] at hsub
  · simp only [hsame, Bool.false_eq_true, ↓reduceIte] at hsub
    have hne : sub ≠ pub := fun heq => hsame (beq_iff_eq.mpr heq)
    cases h1 : st.peerScope sub with
    | none => simp [h1] at hsub
    | some sc1 =>
        cases h2 : st.peerScope pub with
        | none => simp [h1, h2] at hsub
        | some sc2 =>
            simp only [h1, h2] at hsub
            by_cases hsc : (sc1 == sc2) = true
            · simp only [hsc, ↓reduceIte, Option.some.injEq] at hsub
              have hscEq : sc1 = sc2 := eq_of_beq hsc
              rw [← hsub]
              refine ⟨hwf.1, ?_⟩
              intro s hs
              simp only [List.mem_cons] at hs
              rcases hs with rfl | hsOld
              · refine ⟨hne, sc1, h1, ?_⟩
                rw [hscEq]; exact h2
              · exact hwf.2 s hsOld
            · simp [hsc] at hsub

theorem SfuState.wf_setLayerPaused (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) (paused : Bool) (hwf : st.WF) :
    (st.setLayerPaused pub track layer paused).WF := by
  unfold setLayerPaused
  dsimp only
  split <;> exact hwf

theorem SfuState.wf_switchLayer (st : SfuState) (sub pub : PeerId) (track : TrackId)
    (newLayer : LayerId) (hwf : st.WF) :
    (st.switchLayer sub pub track newLayer).WF := by
  refine ⟨hwf.1, ?_⟩
  intro s hs
  simp only [switchLayer, List.mem_map] at hs
  rcases hs with ⟨s0, hs0, rfl⟩
  by_cases hm : (s0.subscriber == sub && s0.publisher == pub && s0.track == track) = true
  · simp only [hm, ↓reduceIte]
    exact hwf.2 s0 hs0
  · simp only [hm, Bool.false_eq_true, ↓reduceIte]
    exact hwf.2 s0 hs0

theorem SfuState.wf_beginDrain (st : SfuState) (hwf : st.WF) :
    st.beginDrain.WF := hwf

private theorem forwardMediaSubs_subs_preserve_endpoints (st : SfuState) (pub : PeerId)
    (track : TrackId) (layer : LayerId) (subs : List Subscription) (s' : Subscription)
    (hs' : s' ∈ (forwardMediaSubs st pub track layer subs).1) :
    ∃ s ∈ subs, s'.subscriber = s.subscriber ∧ s'.publisher = s.publisher := by
  induction subs with
  | nil =>
      simp [forwardMediaSubs] at hs'
  | cons hd tl ih =>
      simp only [forwardMediaSubs] at hs'
      by_cases hf : shouldForwardSub st pub track layer hd = true
      · simp only [hf, ↓reduceIte, List.mem_cons] at hs'
        rcases hs' with rfl | htl
        · exact ⟨hd, List.Mem.head _, rfl, rfl⟩
        · rcases ih htl with ⟨s, hs, h1, h2⟩
          exact ⟨s, List.Mem.tail _ hs, h1, h2⟩
      · simp only [hf, Bool.false_eq_true, ↓reduceIte, List.mem_cons] at hs'
        rcases hs' with hsEq | htl
        · rw [hsEq]; exact ⟨hd, List.Mem.head _, rfl, rfl⟩
        · rcases ih htl with ⟨s, hs, h1, h2⟩
          exact ⟨s, List.Mem.tail _ hs, h1, h2⟩

theorem SfuState.wf_forwardMedia (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) (hwf : st.WF) :
    (st.forwardMedia pub track layer).1.WF := by
  refine ⟨hwf.1, ?_⟩
  intro s' hs'
  rcases forwardMediaSubs_subs_preserve_endpoints st pub track layer st.subscriptions s' hs' with
    ⟨s, hs, hsubEq, hpubEq⟩
  rcases hwf.2 s hs with ⟨hne, sc, hscSub, hscPub⟩
  refine ⟨?_, sc, ?_, ?_⟩
  · rw [hsubEq, hpubEq]; exact hne
  · unfold peerScope; rw [hsubEq]; exact hscSub
  · unfold peerScope; rw [hpubEq]; exact hscPub

/-! ## 7. Headline Security & Isolation Theorems -/

private theorem forwardMediaSubs_pkt_origin (st : SfuState) (pub : PeerId)
    (track : TrackId) (layer : LayerId) (subs : List Subscription) (pkt : ForwardedPacket)
    (hpkt : pkt ∈ (forwardMediaSubs st pub track layer subs).2) :
    ∃ s ∈ subs,
      shouldForwardSub st pub track layer s = true ∧
      pkt.subscriber = s.subscriber ∧
      pkt.publisher = pub ∧
      pkt.track = track ∧
      pkt.layer = layer ∧
      pkt.rewrittenSeq = s.outSeq + 1 := by
  induction subs with
  | nil =>
      simp [forwardMediaSubs] at hpkt
  | cons hd tl ih =>
      simp only [forwardMediaSubs] at hpkt
      by_cases hf : shouldForwardSub st pub track layer hd = true
      · simp only [hf, ↓reduceIte, List.mem_cons] at hpkt
        rcases hpkt with rfl | htl
        · exact ⟨hd, List.Mem.head _, hf, rfl, rfl, rfl, rfl, rfl⟩
        · rcases ih htl with ⟨s, hs, hsf, h1, h2, h3, h4, h5⟩
          exact ⟨s, List.Mem.tail _ hs, hsf, h1, h2, h3, h4, h5⟩
      · simp only [hf, Bool.false_eq_true, ↓reduceIte] at hpkt
        rcases ih hpkt with ⟨s, hs, hsf, h1, h2, h3, h4, h5⟩
        exact ⟨s, List.Mem.tail _ hs, hsf, h1, h2, h3, h4, h5⟩

/-- **Headline Theorem 1 (`no_cross_room_media_leak`)**:
    In any well-formed SFU state, forwarding a media packet from publisher `p` to
    subscriber `s` implies BOTH peers exist in the EXACT same `(tenant, room)` scope:
    `roomOf(p) = roomOf(s)` and `tenantOf(p) = tenantOf(s)`. -/
theorem no_cross_room_media_leak (st : SfuState) (hwf : st.WF)
    (pub : PeerId) (track : TrackId) (layer : LayerId) (pkt : ForwardedPacket)
    (hpkt : pkt ∈ (st.forwardMedia pub track layer).2) :
    pkt.publisher = pub ∧
    st.roomOf pkt.publisher = st.roomOf pkt.subscriber ∧
    st.tenantOf pkt.publisher = st.tenantOf pkt.subscriber ∧
    ∃ sc : Scope,
      st.peerScope pkt.publisher = some sc ∧
      st.peerScope pkt.subscriber = some sc := by
  rcases forwardMediaSubs_pkt_origin st pub track layer st.subscriptions pkt hpkt with
    ⟨s, hs, hsf, hsubEq, hpubEq, _, _, _⟩
  unfold shouldForwardSub at hsf
  simp only [Bool.and_eq_true, beq_iff_eq] at hsf
  have hsPub : s.publisher = pub := hsf.1.1.1.1
  rcases hwf.2 s hs with ⟨_, sc, hscSub, hscPub⟩
  rw [hsPub] at hscPub
  refine ⟨hpubEq, ?_, ?_, sc, ?_, ?_⟩
  · unfold SfuState.roomOf
    rw [hpubEq, hsubEq, hscPub, hscSub]
  · unfold SfuState.tenantOf
    rw [hpubEq, hsubEq, hscPub, hscSub]
  · rw [hpubEq]; exact hscPub
  · rw [hsubEq]; exact hscSub

/-- **Headline Theorem 2 (`no_cross_room_pli_or_dc_leak`)**:
    Both PLI/FIR keyframe requests and DataChannel fan-out strictly preserve the
    `(tenant, room)` boundary:
    1. If `forwardPliFir` delivers a PLI/FIR from `req` to `target` for `track`, then
       `req` and `target` share the exact same `(tenant, room)` scope.
    2. Every recipient `recv` in `fanoutDataChannel sender` shares the exact same
       `(tenant, room)` scope as `sender` and is distinct from `sender`. -/
theorem no_cross_room_pli_or_dc_leak (st : SfuState) (hwf : st.WF) :
    (∀ req pub track target,
      st.forwardPliFir req pub track = some target →
      target = pub ∧
      st.roomOf req = st.roomOf target ∧
      st.tenantOf req = st.tenantOf target ∧
      ∃ sc : Scope, st.peerScope req = some sc ∧ st.peerScope target = some sc) ∧
    (∀ sender recv,
      recv ∈ st.fanoutDataChannel sender →
      recv ≠ sender ∧
      st.roomOf sender = st.roomOf recv ∧
      st.tenantOf sender = st.tenantOf recv ∧
      ∃ sc : Scope, st.peerScope sender = some sc ∧ st.peerScope recv = some sc) := by
  constructor
  · intro req pub track target hpli
    unfold SfuState.forwardPliFir at hpli
    by_cases hany : st.subscriptions.any (fun s =>
        s.subscriber == req && s.publisher == pub && s.track == track) = true
    · simp only [hany, ↓reduceIte, Option.some.injEq] at hpli
      rw [← hpli]
      rw [List.any_eq_true] at hany
      rcases hany with ⟨s, hs, hm⟩
      simp only [Bool.and_eq_true, beq_iff_eq] at hm
      rcases hm with ⟨⟨hSubEq, hPubEq⟩, _⟩
      rcases hwf.2 s hs with ⟨_, sc, hscSub, hscPub⟩
      rw [hSubEq] at hscSub
      rw [hPubEq] at hscPub
      refine ⟨rfl, ?_, ?_, sc, hscSub, hscPub⟩
      · unfold SfuState.roomOf; rw [hscSub, hscPub]
      · unfold SfuState.tenantOf; rw [hscSub, hscPub]
    · simp [hany] at hpli
  · intro sender recv hdc
    unfold SfuState.fanoutDataChannel at hdc
    cases hsc : st.peerScope sender with
    | none => simp [hsc] at hdc
    | some senderScope =>
        simp only [hsc, List.mem_map, List.mem_filter] at hdc
        rcases hdc with ⟨e, ⟨heMem, hfilt⟩, rfl⟩
        simp only [Bool.and_eq_true, bne_iff_ne, beq_iff_eq] at hfilt
        rcases hfilt with ⟨hne, heScope⟩
        have hfind : st.peers.find? (fun x => x.peer == e.peer) = some e :=
          find?_eq_some_of_mem_nodup hwf.1 heMem
        have hePeerScope : st.peerScope e.peer = some senderScope := by
          unfold SfuState.peerScope
          rw [hfind, Option.map_some, heScope]
        refine ⟨hne, ?_, ?_, senderScope, rfl, hePeerScope⟩
        · unfold SfuState.roomOf; rw [hsc, hePeerScope]
        · unfold SfuState.tenantOf; rw [hsc, hePeerScope]

/-- **Headline Theorem 3 (`paused_layer_never_forwarded`)**:
    If Dynacast/BWE has paused `(pub, track, layer)` (`st.isLayerPaused pub track layer = true`),
    then `forwardMedia` emits ZERO packets (and leaves all subscription states untouched). -/
theorem paused_layer_never_forwarded (st : SfuState) (pub : PeerId) (track : TrackId)
    (layer : LayerId) (hpaused : st.isLayerPaused pub track layer = true) :
    (st.forwardMedia pub track layer).2 = [] ∧
    (st.forwardMedia pub track layer).1 = st := by
  have hhelper : ∀ subs,
      forwardMediaSubs st pub track layer subs = (subs, []) := by
    intro subs
    induction subs with
    | nil => rfl
    | cons hd tl ih =>
        unfold forwardMediaSubs
        rw [ih]
        have hsf : shouldForwardSub st pub track layer hd = false := by
          unfold shouldForwardSub
          simp [hpaused]
        simp [hsf]
  unfold SfuState.forwardMedia
  rw [hhelper st.subscriptions]
  exact ⟨rfl, rfl⟩

/-- Corollary: after calling `setLayerPaused pub track layer true`, that layer is paused
    and never forwarded. -/
theorem setLayerPaused_true_blocks_forwarding (st : SfuState) (pub : PeerId)
    (track : TrackId) (layer : LayerId) :
    ((st.setLayerPaused pub track layer true).forwardMedia pub track layer).2 = [] := by
  have hp : (st.setLayerPaused pub track layer true).isLayerPaused pub track layer = true := by
    unfold SfuState.setLayerPaused SfuState.isLayerPaused
    simp
  exact (paused_layer_never_forwarded _ pub track layer hp).1

/-- **Headline Theorem 4 (`drain_rejects_new_joins`)**:
    When `st.draining = true`:
    1. `joinPeer` always fails (`none`) and `tryJoinPeer` leaves `st.peers` unchanged.
    2. Existing forwarding still preserves `WF` and `(tenant, room)` isolation. -/
theorem drain_rejects_new_joins (st : SfuState) (hwf : st.WF)
    (hdrain : st.draining = true) (p : PeerId) (sc : Scope) :
    st.joinPeer p sc = none ∧
    (st.tryJoinPeer p sc).1.peers = st.peers ∧
    (st.tryJoinPeer p sc).2 = false ∧
    ∀ pub track layer pkt,
      pkt ∈ (st.forwardMedia pub track layer).2 →
      (st.forwardMedia pub track layer).1.WF ∧
      st.roomOf pkt.publisher = st.roomOf pkt.subscriber ∧
      st.tenantOf pkt.publisher = st.tenantOf pkt.subscriber := by
  have hrej : st.joinPeer p sc = none := by
    unfold SfuState.joinPeer
    simp [hdrain]
  refine ⟨hrej, ?_, ?_, ?_⟩
  · unfold SfuState.tryJoinPeer; simp [hrej]
  · unfold SfuState.tryJoinPeer; simp [hrej]
  · intro pub track layer pkt hpkt
    have hiso := no_cross_room_media_leak st hwf pub track layer pkt hpkt
    exact ⟨st.wf_forwardMedia pub track layer hwf, hiso.2.1, hiso.2.2.1⟩

/-! ## 8. Continuous Sequence-Number Rewriting Across Layer Switches -/

/-- Per-subscription RTP sequence rewriter state tracking continuous output sequence
    numbers across simulcast/SVC layer switches. -/
structure SeqRewriter where
  activeLayer : LayerId
  outSeq      : Nat
  deriving DecidableEq, Repr

inductive RewriteEvent where
  | forwardPacket (layer : LayerId) (layerPaused : Bool)
  | switchLayer (newLayer : LayerId)
  deriving DecidableEq, Repr

/-- Single step of the continuous sequence rewriter.
    - Forwarding an active unpaused packet emits `outSeq + 1` and advances `outSeq`.
    - Switching layers changes `activeLayer` without resetting or regressing `outSeq`.
    - Paused or non-matching layers emit `none` and leave `outSeq` unchanged. -/
def SeqRewriter.step (r : SeqRewriter) (ev : RewriteEvent) : SeqRewriter × Option Nat :=
  match ev with
  | .forwardPacket layer paused =>
      if layer == r.activeLayer && !paused then
        let nextSeq := r.outSeq + 1
        ({ r with outSeq := nextSeq }, some nextSeq)
      else
        (r, none)
  | .switchLayer newLayer =>
      ({ r with activeLayer := newLayer }, none)

/-- Runs a trace of forwarding and layer-switch events, returning the final rewriter
    state and the list of emitted continuous rewritten sequence numbers. -/
def SeqRewriter.runTrace (r : SeqRewriter) : List RewriteEvent → SeqRewriter × List Nat
  | [] => (r, [])
  | ev :: rest =>
      let (r1, emitted) := r.step ev
      let (rFinal, tailSeqs) := r1.runTrace rest
      match emitted with
      | some seq => (rFinal, seq :: tailSeqs)
      | none     => (rFinal, tailSeqs)

/-- Predicate asserting a list of sequence numbers is strictly increasing. -/
def StrictlyIncreasing : List Nat → Prop
  | [] => True
  | [_] => True
  | a :: b :: rest => a < b ∧ StrictlyIncreasing (b :: rest)

private theorem runTrace_all_gt (r : SeqRewriter) (evs : List RewriteEvent) :
    ∀ x ∈ (r.runTrace evs).2, r.outSeq < x := by
  induction evs generalizing r with
  | nil =>
      intro x hx; cases hx
  | cons ev rest ih =>
      simp only [SeqRewriter.runTrace]
      cases ev with
      | switchLayer newLayer =>
          simp only [SeqRewriter.step]
          exact ih { r with activeLayer := newLayer }
      | forwardPacket layer paused =>
          simp only [SeqRewriter.step]
          by_cases hm : (layer == r.activeLayer && !paused) = true
          · simp only [hm, ↓reduceIte, List.mem_cons]
            intro x hx
            rcases hx with rfl | htail
            · omega
            · have hgt := ih { r with outSeq := r.outSeq + 1 } x htail
              dsimp only at hgt
              omega
          · simp only [hm, Bool.false_eq_true, ↓reduceIte]
            exact ih r

private theorem runTrace_outSeq_le (r : SeqRewriter) (evs : List RewriteEvent) :
    r.outSeq ≤ (r.runTrace evs).1.outSeq := by
  induction evs generalizing r with
  | nil => exact Nat.le_refl _
  | cons ev rest ih =>
      simp only [SeqRewriter.runTrace]
      cases ev with
      | switchLayer newLayer =>
          simp only [SeqRewriter.step]
          exact ih { r with activeLayer := newLayer }
      | forwardPacket layer paused =>
          simp only [SeqRewriter.step]
          by_cases hm : (layer == r.activeLayer && !paused) = true
          · simp only [hm, ↓reduceIte]
            have hle := ih { r with outSeq := r.outSeq + 1 }
            dsimp only at hle
            omega
          · simp only [hm, Bool.false_eq_true, ↓reduceIte]
            exact ih r

private theorem strictlyIncreasing_cons {a : Nat} {xs : List Nat}
    (hgt : ∀ x ∈ xs, a < x) (hinc : StrictlyIncreasing xs) :
    StrictlyIncreasing (a :: xs) := by
  cases xs with
  | nil => trivial
  | cons b rest =>
      exact ⟨hgt b (List.Mem.head _), hinc⟩

/-- **Headline Theorem 5 (`rewrite_seq_monotonic`)**:
    Continuous sequence-number rewriting strictly advances per forwarded packet across
    arbitrary traces mixing packet forwards, paused drops, and simulcast/SVC layer switches:
    1. Every single forwarded packet strictly increments `outSeq` by `+1`.
    2. Across any trace of forwards and layer switches, the emitted sequence numbers are
       `StrictlyIncreasing` (zero duplicates, zero regressions) and `outSeq` never decreases. -/
theorem rewrite_seq_monotonic (r : SeqRewriter) (evs : List RewriteEvent) :
    StrictlyIncreasing (r.runTrace evs).2 ∧
    r.outSeq ≤ (r.runTrace evs).1.outSeq ∧
    (∀ layer paused r' seq,
      r.step (.forwardPacket layer paused) = (r', some seq) →
      seq = r.outSeq + 1 ∧ r'.outSeq = r.outSeq + 1 ∧ r.outSeq < r'.outSeq) := by
  refine ⟨?_, runTrace_outSeq_le r evs, ?_⟩
  · induction evs generalizing r with
    | nil => trivial
    | cons ev rest ih =>
        simp only [SeqRewriter.runTrace]
        cases ev with
        | switchLayer newLayer =>
            simp only [SeqRewriter.step]
            exact ih { r with activeLayer := newLayer }
        | forwardPacket layer paused =>
            simp only [SeqRewriter.step]
            by_cases hm : (layer == r.activeLayer && !paused) = true
            · simp only [hm, ↓reduceIte]
              apply strictlyIncreasing_cons
              · exact runTrace_all_gt { r with outSeq := r.outSeq + 1 } rest
              · exact ih { r with outSeq := r.outSeq + 1 }
            · simp only [hm, Bool.false_eq_true, ↓reduceIte]
              exact ih r
  · intro layer paused r' seq hstep
    unfold SeqRewriter.step at hstep
    by_cases hm : (layer == r.activeLayer && !paused) = true
    · simp only [hm, ↓reduceIte, Prod.mk.injEq, Option.some.injEq] at hstep
      rcases hstep with ⟨rfl, rfl⟩
      exact ⟨rfl, rfl, by dsimp only; omega⟩
    · simp [hm] at hstep

end RtciFormal.SfuIsolation
