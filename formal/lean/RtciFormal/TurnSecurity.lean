/-!
# Formal Verification of RFC 8656 TURN Server Security (`rtci-turn`)

Machine-checked Lean 4 proofs (zero `sorry`, zero custom axioms) of the SSRF peer-policy,
allocation/permission authorization, zero-interruption draining, and unauthenticated
amplification rate-limiting invariants in `rtci-turn/src/server/`:

1. **RFC 6890 IPv4 & Embedded-IPv6 SSRF Prevention (`ssrf_ipv4_blocked`, `ssrf_embedded_ipv6_blocked`)**:
   - Exact mirror of `rtci-turn/src/server/policy.rs` (`DEFAULT_DENIED_IPV4`, `DEFAULT_DENIED_IPV6`,
     `embedded_ipv4`, and `PeerPolicy::is_allowed`).
   - Proves purely in the Lean 4 kernel (only `propext`/`Quot.sound`/`Classical.choice`,
     zero `ofReduceBool`) that every IPv4 special-purpose range (loopback `127.0.0.0/8`,
     RFC 1918 private `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, link-local / cloud
     metadata `169.254.0.0/16`, CGNAT `100.64.0.0/10`, multicast `224.0.0.0/4`, reserved
     `240.0.0.0/4`, broadcast `255.255.255.255/32`, unspecified `0.0.0.0/8`), every IPv6
     special-purpose range (loopback `::1/128`, unspecified `::/96`, ULA `fc00::/7`,
     link-local `fe80::/10`, multicast `ff00::/8`, local NAT64 `64:ff9b:1::/48`), AND every
     IPv4-mapped (`::ffff:0:0/96`), NAT64 (`64:ff9b::/96`), and 6to4 (`2002::/16`) address
     embedding any blocked IPv4 address can NEVER pass `defaultPeerPolicyAllows`.
2. **Allocation + Permission / Channel-Binding Relay Gate (`relay_requires_valid_alloc_and_perm`)**:
   - `relayData` succeeds ONLY IF there exists a non-expired allocation for `client`, an
     active non-expired permission OR channel binding for `(client, peer)`, AND `peer` passes
     the server's `PeerPolicy`.
3. **Zero-Interruption Drain Safety (`draining_never_creates_allocation`)**:
   - When `server.draining = true`, `handleAllocate` rejects new allocations without mutating
     `server.allocations`, while existing allocations remain intact and refreshable.
4. **Per-Prefix Unauthenticated Amplification Bound (`unauth_amplification_bounded`)**:
   - Per-prefix (`/32` IPv4, `/64` IPv6) token bucket strictly bounds total unauthenticated
     401 challenge response bytes over any window `Δt = tEnd - tStart` to
     `(burst + rate * Δt) * maxChallengeBytes`.
-/

namespace RtciFormal.TurnSecurity

/-! ## 1. IPv4 (`UInt32`), IPv6 (`UInt128`), CIDR Ranges & Embedded-IPv4 Extraction -/

/-- 128-bit IPv6 address representation. -/
abbrev UInt128 := BitVec 128

inductive IpAddr where
  | v4 (addr : UInt32)
  | v6 (addr : UInt128)
  deriving DecidableEq, Repr

/-- Bitmask with `prefixLen` leading `1` bits for IPv4 (`rtci-turn/src/server/policy.rs:mask32`). -/
def mask32 (prefixLen : Nat) : UInt32 :=
  if prefixLen == 0 then 0
  else if prefixLen ≥ 32 then (0xFFFFFFFF : UInt32)
  else (0xFFFFFFFF : UInt32) <<< UInt32.ofNat (32 - prefixLen)

/-- Bitmask with `prefixLen` leading `1` bits for IPv6 (`rtci-turn/src/server/policy.rs:mask128`). -/
def mask128 (prefixLen : Nat) : UInt128 :=
  if prefixLen == 0 then 0#128
  else if prefixLen ≥ 128 then BitVec.allOnes 128
  else (BitVec.allOnes 128) <<< (128 - prefixLen)

structure Ipv4Range where
  network   : UInt32
  prefixLen : Nat
  deriving DecidableEq, Repr

structure Ipv6Range where
  network   : UInt128
  prefixLen : Nat
  deriving DecidableEq, Repr

def Ipv4Range.contains (r : Ipv4Range) (ip : UInt32) : Bool :=
  (ip &&& mask32 r.prefixLen) == (r.network &&& mask32 r.prefixLen)

def Ipv6Range.contains (r : Ipv6Range) (ip : UInt128) : Bool :=
  (ip &&& mask128 r.prefixLen) == (r.network &&& mask128 r.prefixLen)

/-- Helper to construct a 32-bit IPv4 address from 4 octets. -/
def ipv4 (a b c d : Nat) : UInt32 :=
  UInt32.ofNat ((a <<< 24) ||| (b <<< 16) ||| (c <<< 8) ||| d)

/-- Helper to construct a 128-bit IPv6 address from 8 16-bit hextets. -/
def ipv6 (h0 h1 h2 h3 h4 h5 h6 h7 : Nat) : UInt128 :=
  BitVec.ofNat 128
    ((h0 <<< 112) ||| (h1 <<< 96) ||| (h2 <<< 80) ||| (h3 <<< 64) |||
     (h4 <<< 48)  ||| (h5 <<< 32) ||| (h6 <<< 16) ||| h7)

/-- Exact mirror of `DEFAULT_DENIED_IPV4` (`rtci-turn/src/server/policy.rs:124-142`). -/
def defaultDeniedIpv4 : List Ipv4Range :=
  [ { network := ipv4 0 0 0 0,       prefixLen := 8 }   -- 0.0.0.0/8 unspecified
  , { network := ipv4 10 0 0 0,      prefixLen := 8 }   -- 10.0.0.0/8 RFC 1918
  , { network := ipv4 100 64 0 0,    prefixLen := 10 }  -- 100.64.0.0/10 CGNAT
  , { network := ipv4 127 0 0 0,     prefixLen := 8 }   -- 127.0.0.0/8 loopback
  , { network := ipv4 169 254 0 0,   prefixLen := 16 }  -- 169.254.0.0/16 link-local / metadata
  , { network := ipv4 172 16 0 0,    prefixLen := 12 }  -- 172.16.0.0/12 RFC 1918
  , { network := ipv4 192 0 0 0,     prefixLen := 24 }  -- 192.0.0.0/24 IETF protocol
  , { network := ipv4 192 0 2 0,     prefixLen := 24 }  -- 192.0.2.0/24 TEST-NET-1
  , { network := ipv4 192 88 99 0,   prefixLen := 24 }  -- 192.88.99.0/24 6to4 relay
  , { network := ipv4 192 168 0 0,   prefixLen := 16 }  -- 192.168.0.0/16 RFC 1918
  , { network := ipv4 198 18 0 0,    prefixLen := 15 }  -- 198.18.0.0/15 benchmarking
  , { network := ipv4 198 51 100 0,  prefixLen := 24 }  -- 198.51.100.0/24 TEST-NET-2
  , { network := ipv4 203 0 113 0,   prefixLen := 24 }  -- 203.0.113.0/24 TEST-NET-3
  , { network := ipv4 224 0 0 0,     prefixLen := 4 }   -- 224.0.0.0/4 multicast
  , { network := ipv4 240 0 0 0,     prefixLen := 4 }   -- 240.0.0.0/4 reserved
  , { network := ipv4 255 255 255 255, prefixLen := 32 } -- 255.255.255.255/32 broadcast
  ]

/-- Exact mirror of `DEFAULT_DENIED_IPV6` (`rtci-turn/src/server/policy.rs:148-174`). -/
def defaultDeniedIpv6 : List Ipv6Range :=
  [ { network := ipv6 0 0 0 0 0 0 0 0,           prefixLen := 96 }  -- ::/96 (incl. :: and ::1)
  , { network := ipv6 0 0 0 0 0 0 0 1,           prefixLen := 128 } -- ::1/128 loopback
  , { network := ipv6 0x0064 0xff9b 1 0 0 0 0 0, prefixLen := 48 }  -- 64:ff9b:1::/48 local NAT64
  , { network := ipv6 0x0100 0 0 0 0 0 0 0,      prefixLen := 64 }  -- 100::/64 discard
  , { network := ipv6 0x2001 0 0 0 0 0 0 0,      prefixLen := 23 }  -- 2001::/23 IETF protocol
  , { network := ipv6 0x2001 0x0db8 0 0 0 0 0 0, prefixLen := 32 }  -- 2001:db8::/32 doc
  , { network := ipv6 0x3fff 0 0 0 0 0 0 0,      prefixLen := 20 }  -- 3fff::/20 doc
  , { network := ipv6 0xfc00 0 0 0 0 0 0 0,      prefixLen := 7 }   -- fc00::/7 ULA
  , { network := ipv6 0xfe80 0 0 0 0 0 0 0,      prefixLen := 10 }  -- fe80::/10 link-local
  , { network := ipv6 0xfec0 0 0 0 0 0 0 0,      prefixLen := 10 }  -- fec0::/10 site-local
  , { network := ipv6 0xff00 0 0 0 0 0 0 0,      prefixLen := 8 }   -- ff00::/8 multicast
  ]

/-- Extracts an embedded IPv4 address from an IPv6 address (`rtci-turn/src/server/policy.rs:265`):
    - IPv4-mapped `::ffff:0:0/96` (RFC 4291) -> low 32 bits
    - NAT64 well-known prefix `64:ff9b::/96` (RFC 6052) -> low 32 bits
    - 6to4 `2002::/16` (RFC 3056) -> bits `[111:80]` (bytes 2..6) -/
def embeddedIpv4 (v6 : UInt128) : Option UInt32 :=
  if (v6 >>> 32) == (BitVec.ofNat 128 0x0000FFFF) then
    some (UInt32.ofBitVec (v6.extractLsb' 0 32))
  else if (v6 >>> 32) == (BitVec.ofNat 128 0x0064FF9B0000000000000000) then
    some (UInt32.ofBitVec (v6.extractLsb' 0 32))
  else if (v6 >>> 112) == (BitVec.ofNat 128 0x2002) then
    some (UInt32.ofBitVec (v6.extractLsb' 80 32))
  else
    none

/-- Constructs an IPv4-mapped IPv6 address `::ffff:a.b.c.d`. -/
def ipv4Mapped (v4 : UInt32) : UInt128 :=
  (BitVec.ofNat 128 0x0000FFFF <<< 32) ||| (v4.toBitVec.zeroExtend 128)

/-- Constructs a NAT64 well-known-prefix IPv6 address `64:ff9b::a.b.c.d`. -/
def nat64WellKnown (v4 : UInt32) : UInt128 :=
  (BitVec.ofNat 128 0x0064FF9B0000000000000000 <<< 32) ||| (v4.toBitVec.zeroExtend 128)

/-- Constructs a 6to4 IPv6 address `2002:aabb:ccdd:<80-bit-host>`. -/
def sixToFour (v4 : UInt32) (host80 : BitVec 80) : UInt128 :=
  (BitVec.ofNat 128 0x2002 <<< 112) |||
  ((v4.toBitVec.zeroExtend 128) <<< 80) |||
  (host80.zeroExtend 128)

/-- `PeerPolicy` mirroring `rtci-turn/src/server/policy.rs`. -/
structure PeerPolicy where
  deniedV4  : List Ipv4Range
  deniedV6  : List Ipv6Range
  allowedV4 : List Ipv4Range
  allowedV6 : List Ipv6Range
  deriving DecidableEq, Repr

/-- Default RFC 6890 SSRF-hardened TURN peer policy (`PeerPolicy::new()`). -/
def defaultPeerPolicy : PeerPolicy :=
  { deniedV4 := defaultDeniedIpv4
    deniedV6 := defaultDeniedIpv6
    allowedV4 := []
    allowedV6 := [] }

/-- Evaluates whether `policy` permits relaying to `ip` (`PeerPolicy::is_allowed`). -/
def peerPolicyAllows (policy : PeerPolicy) (ip : IpAddr) : Bool :=
  match ip with
  | .v4 v4 =>
      if policy.allowedV4.any (fun r => r.contains v4) then
        true
      else
        !(policy.deniedV4.any (fun r => r.contains v4))
  | .v6 v6 =>
      let emb := embeddedIpv4 v6
      let allowedDirect := policy.allowedV6.any (fun r => r.contains v6)
      let allowedEmb := match emb with
        | some v4 => policy.allowedV4.any (fun r => r.contains v4)
        | none    => false
      if allowedDirect || allowedEmb then
        true
      else
        let deniedDirect := policy.deniedV6.any (fun r => r.contains v6)
        let deniedEmb := match emb with
          | some v4 => policy.deniedV4.any (fun r => r.contains v4)
          | none    => false
        !(deniedDirect || deniedEmb)

/-- Predicate: IPv4 address falls in any RFC 6890 special-purpose range. -/
def isSpecialIpv4 (ip : UInt32) : Bool :=
  defaultDeniedIpv4.any (fun r => r.contains ip)

/-- Predicate: IPv6 address falls directly in any RFC 6890 special-purpose range. -/
def isSpecialIpv6 (ip : UInt128) : Bool :=
  defaultDeniedIpv6.any (fun r => r.contains ip)

/-! ## 2. Machine-Checked Bit-Vector Proofs of Embedded Extraction & SSRF Blocking -/

private theorem nat_testBit_false_of_lt (n i : Nat) (h : n < 2 ^ i) : n.testBit i = false := by
  simp only [Nat.testBit, Nat.shiftRight_eq_div_pow, Nat.div_eq_of_lt h]
  rfl

private theorem bv_ipv4Mapped_extract (v4 : BitVec 32) :
    let v6 : BitVec 128 := (BitVec.ofNat 128 0x0000FFFF <<< 32) ||| (v4.zeroExtend 128)
    (v6 >>> 32) = BitVec.ofNat 128 0x0000FFFF ∧
    v6.extractLsb' 0 32 = v4 := by
  dsimp only
  constructor
  · apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_ushiftRight, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth]
    have hge : 32 ≤ 32 + i := by omega
    have hnotlt : ¬ (32 + i < 32) := by omega
    have hsub : 32 + i - 32 = i := by omega
    by_cases hlt128 : 32 + i < 128
    · simp [hge, hnotlt, hsub, hlt128]
    · have hzero : (BitVec.ofNat 128 0x0000FFFF).getLsbD i = false := by
        have hgt16 : 16 ≤ i := by omega
        have hlt : 0x0000FFFF < 2 ^ i :=
          Nat.lt_of_lt_of_le (by decide : 0x0000FFFF < 2 ^ 16) (Nat.pow_le_pow_right (by omega) hgt16)
        simp [BitVec.getLsbD_ofNat, nat_testBit_false_of_lt _ _ hlt]
      simp [hlt128, hnotlt, hzero]
  · apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth, Nat.zero_add]
    have hnotge : ¬ (32 ≤ i) := by omega
    have hi128 : i < 128 := by omega
    simp [hi, hi128, hnotge]

private theorem bv_nat64_extract (v4 : BitVec 32) :
    let v6 : BitVec 128 :=
      (BitVec.ofNat 128 0x0064FF9B0000000000000000 <<< 32) ||| (v4.zeroExtend 128)
    (v6 >>> 32) ≠ BitVec.ofNat 128 0x0000FFFF ∧
    (v6 >>> 32) = BitVec.ofNat 128 0x0064FF9B0000000000000000 ∧
    v6.extractLsb' 0 32 = v4 := by
  dsimp only
  have hshift :
      (((BitVec.ofNat 128 0x0064FF9B0000000000000000 <<< 32) ||| v4.zeroExtend 128) >>> 32) =
        BitVec.ofNat 128 0x0064FF9B0000000000000000 := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_ushiftRight, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth]
    have hge : 32 ≤ 32 + i := by omega
    have hnotlt : ¬ (32 + i < 32) := by omega
    have hsub : 32 + i - 32 = i := by omega
    by_cases hlt128 : 32 + i < 128
    · simp [hge, hnotlt, hsub, hlt128]
    · have hgt96 : 96 ≤ i := by omega
      have hzero : (BitVec.ofNat 128 0x0064FF9B0000000000000000).getLsbD i = false := by
        have hlt : 0x0064FF9B0000000000000000 < 2 ^ i :=
          Nat.lt_of_lt_of_le (by decide : 0x0064FF9B0000000000000000 < 2 ^ 96) (Nat.pow_le_pow_right (by omega) hgt96)
        simp [BitVec.getLsbD_ofNat, nat_testBit_false_of_lt _ _ hlt]
      simp [hlt128, hnotlt, hzero]
  refine ⟨?_, hshift, ?_⟩
  · rw [hshift]; decide
  · apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth, Nat.zero_add]
    have hnotge : ¬ (32 ≤ i) := by omega
    have hi128 : i < 128 := by omega
    simp [hi, hi128, hnotge]

private theorem bv_sixToFour_extract (v4 : BitVec 32) (host80 : BitVec 80) :
    let v6 : BitVec 128 :=
      (BitVec.ofNat 128 0x2002 <<< 112) |||
      ((v4.zeroExtend 128) <<< 80) |||
      (host80.zeroExtend 128)
    (v6 >>> 32) ≠ BitVec.ofNat 128 0x0000FFFF ∧
    (v6 >>> 32) ≠ BitVec.ofNat 128 0x0064FF9B0000000000000000 ∧
    (v6 >>> 112) = BitVec.ofNat 128 0x2002 ∧
    v6.extractLsb' 80 32 = v4 := by
  intro v6
  have hbit93 : (v6 >>> 32).getLsbD 93 = true := by
    simp [v6, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth, BitVec.getLsbD_ofNat]
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro heq
    have hb := congrArg (fun x => x.getLsbD 93) heq
    dsimp only at hb
    rw [hbit93] at hb
    revert hb; decide
  · intro heq
    have hb := congrArg (fun x => x.getLsbD 93) heq
    dsimp only at hb
    rw [hbit93] at hb
    revert hb; decide
  · apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [v6, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth]
    by_cases hlt16 : i < 16
    · have h1 : 112 + i < 128 := by omega
      have h2 : ¬ (112 + i < 112) := by omega
      have h3 : 112 + i - 112 = i := by omega
      have h4 : ¬ (112 + i < 80) := by omega
      have h5 : v4.getLsbD (112 + i - 80) = false := BitVec.getLsbD_of_ge v4 _ (by omega)
      have h6 : host80.getLsbD (112 + i) = false := BitVec.getLsbD_of_ge host80 _ (by omega)
      simp [h1, h2, h3, h4, h5, h6]
    · have hnot128 : ¬ (112 + i < 128) := by omega
      have hge16 : 16 ≤ i := by omega
      have hzero : (BitVec.ofNat 128 0x2002).getLsbD i = false := by
        have hlt : 0x2002 < 2 ^ i :=
          Nat.lt_of_lt_of_le (by decide : 0x2002 < 2 ^ 16) (Nat.pow_le_pow_right (by omega) hge16)
        simp [BitVec.getLsbD_ofNat, nat_testBit_false_of_lt _ _ hlt]
      simp [hnot128, hzero]
  · apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [v6, BitVec.getLsbD_extractLsb', BitVec.getLsbD_or, BitVec.getLsbD_shiftLeft,
      BitVec.getLsbD_setWidth]
    have h1 : 80 + i < 112 := by omega
    have h2 : 80 + i < 128 := by omega
    have h3 : ¬ (80 + i < 80) := by omega
    have h4 : 80 + i - 80 = i := by omega
    have h5 : i < 128 := by omega
    simp [hi, h1, h2, h3, h4, h5]

theorem embeddedIpv4_ipv4Mapped (v4 : UInt32) :
    embeddedIpv4 (ipv4Mapped v4) = some v4 := by
  unfold embeddedIpv4 ipv4Mapped
  have h := bv_ipv4Mapped_extract v4.toBitVec
  dsimp only at h
  rw [h.1, h.2]
  simp

theorem embeddedIpv4_nat64WellKnown (v4 : UInt32) :
    embeddedIpv4 (nat64WellKnown v4) = some v4 := by
  unfold embeddedIpv4 nat64WellKnown
  have h := bv_nat64_extract v4.toBitVec
  dsimp only at h
  have hne : ((BitVec.ofNat 128 0x0064FF9B0000000000000000 <<< 32 ||| v4.toBitVec.zeroExtend 128) >>> 32 ==
      BitVec.ofNat 128 0x0000FFFF) = false := beq_false_of_ne h.1
  rw [hne, h.2.1, h.2.2]
  simp

theorem embeddedIpv4_sixToFour (v4 : UInt32) (host80 : BitVec 80) :
    embeddedIpv4 (sixToFour v4 host80) = some v4 := by
  unfold embeddedIpv4 sixToFour
  have h := bv_sixToFour_extract v4.toBitVec host80
  dsimp only at h
  have hne1 : ((BitVec.ofNat 128 0x2002 <<< 112 ||| v4.toBitVec.zeroExtend 128 <<< 80 ||| host80.zeroExtend 128) >>> 32 ==
      BitVec.ofNat 128 0x0000FFFF) = false := beq_false_of_ne h.1
  have hne2 : ((BitVec.ofNat 128 0x2002 <<< 112 ||| v4.toBitVec.zeroExtend 128 <<< 80 ||| host80.zeroExtend 128) >>> 32 ==
      BitVec.ofNat 128 0x0064FF9B0000000000000000) = false := beq_false_of_ne h.2.1
  rw [hne1, hne2, h.2.2.1, h.2.2.2]
  simp

/-- **Headline Theorem 1 (`ssrf_ipv4_blocked`)**:
    No IPv4 address in ANY RFC 6890 special-purpose range (loopback `127.0.0.0/8`,
    RFC 1918 private, link-local `169.254.0.0/16`, CGNAT `100.64.0.0/10`, multicast,
    reserved, broadcast, unspecified, or documentation ranges) can ever pass
    `peerPolicyAllows defaultPeerPolicy`. -/
theorem ssrf_ipv4_blocked (ip : UInt32) (hspec : isSpecialIpv4 ip = true) :
    peerPolicyAllows defaultPeerPolicy (.v4 ip) = false := by
  unfold peerPolicyAllows defaultPeerPolicy
  simp [isSpecialIpv4] at hspec ⊢
  exact hspec

private theorem bv_and_shiftMask_eq_of_ushiftRight {w : Nat} (bv pfx : BitVec w) (shift : Nat)
    (hr : bv >>> shift = pfx) :
    bv &&& (BitVec.allOnes w <<< shift) = pfx <<< shift := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_and, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_allOnes]
  by_cases hlt : i < shift
  · simp [hlt]
  · have hbit := congrArg (fun x => x.getLsbD (i - shift)) hr
    simp only [BitVec.getLsbD_ushiftRight] at hbit
    have hidx : shift + (i - shift) = i := by omega
    rw [hidx] at hbit
    have hsub : i - shift < w := by omega
    simp [hlt, hi, hsub]
    rw [← BitVec.getLsbD_eq_getElem hi, ← BitVec.getLsbD_eq_getElem hsub]
    exact hbit

private theorem bv_named_ranges_in_masks (bv : BitVec 32)
    (hrange :
      (bv >>> 24) = 127#32 ∨
      (bv >>> 24) = 10#32 ∨
      (bv >>> 20) = 0xAC1#32 ∨
      (bv >>> 16) = 0xC0A8#32 ∨
      (bv >>> 16) = 0xA9FE#32 ∨
      (bv >>> 22) = 0x191#32 ∨
      (bv >>> 28) = 0xE#32 ∨
      bv = 0xFFFFFFFF#32) :
    (bv &&& 0xFF000000#32) = 0x7F000000#32 ∨
    (bv &&& 0xFF000000#32) = 0x0A000000#32 ∨
    (bv &&& 0xFFF00000#32) = 0xAC100000#32 ∨
    (bv &&& 0xFFFF0000#32) = 0xC0A80000#32 ∨
    (bv &&& 0xFFFF0000#32) = 0xA9FE0000#32 ∨
    (bv &&& 0xFFC00000#32) = 0x64400000#32 ∨
    (bv &&& 0xF0000000#32) = 0xE0000000#32 ∨
    (bv &&& 0xFFFFFFFF#32) = 0xFFFFFFFF#32 := by
  rcases hrange with h | h | h | h | h | h | h | h
  · left; exact bv_and_shiftMask_eq_of_ushiftRight bv 127#32 24 h
  · right; left; exact bv_and_shiftMask_eq_of_ushiftRight bv 10#32 24 h
  · right; right; left; exact bv_and_shiftMask_eq_of_ushiftRight bv 0xAC1#32 20 h
  · right; right; right; left; exact bv_and_shiftMask_eq_of_ushiftRight bv 0xC0A8#32 16 h
  · right; right; right; right; left; exact bv_and_shiftMask_eq_of_ushiftRight bv 0xA9FE#32 16 h
  · right; right; right; right; right; left; exact bv_and_shiftMask_eq_of_ushiftRight bv 0x191#32 22 h
  · right; right; right; right; right; right; left; exact bv_and_shiftMask_eq_of_ushiftRight bv 0xE#32 28 h
  · right; right; right; right; right; right; right; rw [h]; decide

/-- Explicit bit-level verification that each major RFC 6890 IPv4 class is covered by
    `isSpecialIpv4` and therefore blocked by `ssrf_ipv4_blocked`. -/
theorem ssrf_ipv4_named_ranges_blocked (ip : UInt32)
    (hrange :
      (ip.toBitVec >>> 24) = 127#32 ∨                 -- 127.0.0.0/8 loopback
      (ip.toBitVec >>> 24) = 10#32 ∨                  -- 10.0.0.0/8 RFC 1918
      (ip.toBitVec >>> 20) = 0xAC1#32 ∨               -- 172.16.0.0/12 RFC 1918
      (ip.toBitVec >>> 16) = 0xC0A8#32 ∨              -- 192.168.0.0/16 RFC 1918
      (ip.toBitVec >>> 16) = 0xA9FE#32 ∨              -- 169.254.0.0/16 link-local/metadata
      (ip.toBitVec >>> 22) = 0x191#32 ∨               -- 100.64.0.0/10 CGNAT
      (ip.toBitVec >>> 28) = 0xE#32 ∨                 -- 224.0.0.0/4 multicast
      ip.toBitVec = 0xFFFFFFFF#32) :                  -- 255.255.255.255 broadcast
    peerPolicyAllows defaultPeerPolicy (.v4 ip) = false := by
  apply ssrf_ipv4_blocked
  have hmask := bv_named_ranges_in_masks ip.toBitVec hrange
  unfold isSpecialIpv4 defaultDeniedIpv4
  rw [List.any_eq_true]
  rcases hmask with h1 | h2 | h3 | h4 | h5 | h6 | h7 | h8
  · refine ⟨{ network := ipv4 127 0 0 0, prefixLen := 8 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h1
  · refine ⟨{ network := ipv4 10 0 0 0, prefixLen := 8 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h2
  · refine ⟨{ network := ipv4 172 16 0 0, prefixLen := 12 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h3
  · refine ⟨{ network := ipv4 192 168 0 0, prefixLen := 16 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h4
  · refine ⟨{ network := ipv4 169 254 0 0, prefixLen := 16 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h5
  · refine ⟨{ network := ipv4 100 64 0 0, prefixLen := 10 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h6
  · refine ⟨{ network := ipv4 224 0 0 0, prefixLen := 4 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h7
  · refine ⟨{ network := ipv4 255 255 255 255, prefixLen := 32 }, by decide, ?_⟩
    simp only [Ipv4Range.contains, beq_iff_eq]
    exact UInt32.eq_of_toBitVec_eq h8

/-- Direct RFC 6890 IPv6 special ranges (loopback `::1`, ULA `fc00::/7`, link-local
    `fe80::/10`, multicast `ff00::/8`, etc.) are always blocked. -/
theorem ssrf_ipv6_direct_blocked (v6 : UInt128) (hspec : isSpecialIpv6 v6 = true) :
    peerPolicyAllows defaultPeerPolicy (.v6 v6) = false := by
  unfold peerPolicyAllows defaultPeerPolicy
  unfold isSpecialIpv6 at hspec
  cases hemb : embeddedIpv4 v6 <;> simp [hemb, hspec]

/-- Explicit bit-level verification that IPv6 loopback (`::1`), ULA (`fc00::/7`),
    link-local (`fe80::/10`), and multicast (`ff00::/8`) are covered by `isSpecialIpv6`
    and blocked by `peerPolicyAllows defaultPeerPolicy`. -/
theorem ssrf_ipv6_named_ranges_blocked (v6 : UInt128)
    (hrange :
      v6 = BitVec.ofNat 128 1 ∨                             -- ::1/128 loopback
      (v6 >>> 121) = BitVec.ofNat 128 0x7E ∨                -- fc00::/7 ULA
      (v6 >>> 118) = BitVec.ofNat 128 0x3FA ∨               -- fe80::/10 link-local
      (v6 >>> 120) = BitVec.ofNat 128 0xFF) :               -- ff00::/8 multicast
    peerPolicyAllows defaultPeerPolicy (.v6 v6) = false := by
  apply ssrf_ipv6_direct_blocked
  unfold isSpecialIpv6 defaultDeniedIpv6
  rw [List.any_eq_true]
  rcases hrange with h1 | h2 | h3 | h4
  · refine ⟨{ network := ipv6 0 0 0 0 0 0 0 1, prefixLen := 128 }, by decide, ?_⟩
    rw [h1]; decide
  · refine ⟨{ network := ipv6 0xfc00 0 0 0 0 0 0 0, prefixLen := 7 }, by decide, ?_⟩
    simp only [Ipv6Range.contains, beq_iff_eq]
    exact bv_and_shiftMask_eq_of_ushiftRight v6 (BitVec.ofNat 128 0x7E) 121 h2
  · refine ⟨{ network := ipv6 0xfe80 0 0 0 0 0 0 0, prefixLen := 10 }, by decide, ?_⟩
    simp only [Ipv6Range.contains, beq_iff_eq]
    exact bv_and_shiftMask_eq_of_ushiftRight v6 (BitVec.ofNat 128 0x3FA) 118 h3
  · refine ⟨{ network := ipv6 0xff00 0 0 0 0 0 0 0, prefixLen := 8 }, by decide, ?_⟩
    simp only [Ipv6Range.contains, beq_iff_eq]
    exact bv_and_shiftMask_eq_of_ushiftRight v6 (BitVec.ofNat 128 0xFF) 120 h4

/-- **Headline Theorem 2 (`ssrf_embedded_ipv6_blocked`)**:
    No IPv6 address carrying an embedded RFC 6890 special IPv4 address — whether via
    IPv4-mapped (`::ffff:0:0/96`), NAT64 (`64:ff9b::/96`), or 6to4 (`2002::/16`) —
    can EVER pass `peerPolicyAllows defaultPeerPolicy`. -/
theorem ssrf_embedded_ipv6_blocked (v6 : UInt128) (v4 : UInt32)
    (hemb : embeddedIpv4 v6 = some v4) (hspec : isSpecialIpv4 v4 = true) :
    peerPolicyAllows defaultPeerPolicy (.v6 v6) = false := by
  unfold peerPolicyAllows defaultPeerPolicy
  simp only [List.any_nil, Bool.or_false, hemb, Bool.false_eq_true, ↓reduceIte,
    Bool.not_eq_false', Bool.or_eq_true]
  right
  exact hspec

/-- Explicit corollary for all three IPv6 embedding mechanisms (`ipv4Mapped`, `nat64WellKnown`,
    `sixToFour`). -/
theorem ssrf_all_three_embeddings_blocked (v4 : UInt32) (host80 : BitVec 80)
    (hspec : isSpecialIpv4 v4 = true) :
    peerPolicyAllows defaultPeerPolicy (.v6 (ipv4Mapped v4)) = false ∧
    peerPolicyAllows defaultPeerPolicy (.v6 (nat64WellKnown v4)) = false ∧
    peerPolicyAllows defaultPeerPolicy (.v6 (sixToFour v4 host80)) = false :=
  ⟨ssrf_embedded_ipv6_blocked _ v4 (embeddedIpv4_ipv4Mapped v4) hspec,
   ssrf_embedded_ipv6_blocked _ v4 (embeddedIpv4_nat64WellKnown v4) hspec,
   ssrf_embedded_ipv6_blocked _ v4 (embeddedIpv4_sixToFour v4 host80) hspec⟩

/-! ## 3. Allocation Auth, Permissions, Channel Bindings & Graceful Drain (RFC 8656) -/

abbrev ClientId := Nat

structure Allocation where
  client      : ClientId
  expiresAtMs : Nat
  deriving DecidableEq, Repr

structure Permission where
  client      : ClientId
  peer        : IpAddr
  expiresAtMs : Nat
  deriving DecidableEq, Repr

structure ChannelBinding where
  client      : ClientId
  channel     : Nat
  peer        : IpAddr
  expiresAtMs : Nat
  deriving DecidableEq, Repr

structure TurnServerState where
  draining    : Bool
  peerPolicy  : PeerPolicy
  allocations : List Allocation
  permissions : List Permission
  bindings    : List ChannelBinding
  deriving DecidableEq, Repr

inductive AllocateOutcome where
  | created
  | rejectedDraining
  | rejectedDuplicate
  deriving DecidableEq, Repr

/-- Checks whether `client` has an active (unexpired) allocation at `nowMs`. -/
def TurnServerState.hasActiveAlloc (st : TurnServerState) (nowMs : Nat) (client : ClientId) : Bool :=
  st.allocations.any (fun a => a.client == client && nowMs < a.expiresAtMs)

/-- Checks whether `(client, peer)` has an active permission at `nowMs`. -/
def TurnServerState.hasActivePerm (st : TurnServerState) (nowMs : Nat)
    (client : ClientId) (peer : IpAddr) : Bool :=
  st.permissions.any (fun p => p.client == client && p.peer == peer && nowMs < p.expiresAtMs)

/-- Checks whether `(client, peer)` has an active channel binding at `nowMs`. -/
def TurnServerState.hasActiveBinding (st : TurnServerState) (nowMs : Nat)
    (client : ClientId) (peer : IpAddr) : Bool :=
  st.bindings.any (fun b => b.client == client && b.peer == peer && nowMs < b.expiresAtMs)

/-- RFC 8656 relay authorization gate (`Send` indication or `ChannelData`).
    Returns `some payloadLen` iff:
    1. `client` has an active non-expired allocation,
    2. `peer` is allowed by `st.peerPolicy`, AND
    3. `(client, peer)` has an active non-expired permission OR channel binding. -/
def TurnServerState.relayData (st : TurnServerState) (nowMs : Nat)
    (client : ClientId) (peer : IpAddr) (payloadLen : Nat) : Option Nat :=
  if st.hasActiveAlloc nowMs client &&
     peerPolicyAllows st.peerPolicy peer &&
     (st.hasActivePerm nowMs client peer || st.hasActiveBinding nowMs client peer) then
    some payloadLen
  else
    none

/-- **Headline Theorem 3 (`relay_requires_valid_alloc_and_perm`)**:
    `relayData` succeeds ONLY IF there exists a non-expired allocation for `client`,
    `peerPolicyAllows st.peerPolicy peer = true`, AND there exists either a non-expired
    permission OR a non-expired channel binding for `(client, peer)`. -/
theorem relay_requires_valid_alloc_and_perm (st : TurnServerState) (nowMs : Nat)
    (client : ClientId) (peer : IpAddr) (payloadLen outLen : Nat)
    (hrelay : st.relayData nowMs client peer payloadLen = some outLen) :
    (∃ a ∈ st.allocations, a.client = client ∧ nowMs < a.expiresAtMs) ∧
    peerPolicyAllows st.peerPolicy peer = true ∧
    ((∃ p ∈ st.permissions, p.client = client ∧ p.peer = peer ∧ nowMs < p.expiresAtMs) ∨
     (∃ b ∈ st.bindings, b.client = client ∧ b.peer = peer ∧ nowMs < b.expiresAtMs)) := by
  unfold TurnServerState.relayData at hrelay
  by_cases hcond : (st.hasActiveAlloc nowMs client &&
      peerPolicyAllows st.peerPolicy peer &&
      (st.hasActivePerm nowMs client peer || st.hasActiveBinding nowMs client peer)) = true
  · simp only [Bool.and_eq_true, Bool.or_eq_true] at hcond
    rcases hcond with ⟨⟨halloc, hpol⟩, hpermOrBind⟩
    refine ⟨?_, hpol, ?_⟩
    · unfold TurnServerState.hasActiveAlloc at halloc
      rw [List.any_eq_true] at halloc
      rcases halloc with ⟨a, ha, hpred⟩
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hpred
      exact ⟨a, ha, hpred.1, hpred.2⟩
    · rcases hpermOrBind with hperm | hbind
      · left
        unfold TurnServerState.hasActivePerm at hperm
        rw [List.any_eq_true] at hperm
        rcases hperm with ⟨p, hp, hpred⟩
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hpred
        exact ⟨p, hp, hpred.1.1, hpred.1.2, hpred.2⟩
      · right
        unfold TurnServerState.hasActiveBinding at hbind
        rw [List.any_eq_true] at hbind
        rcases hbind with ⟨b, hb, hpred⟩
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hpred
        exact ⟨b, hb, hpred.1.1, hpred.1.2, hpred.2⟩
  · simp [hcond] at hrelay

/-- Handles an RFC 8656 `Allocate` request (`rtci-turn/src/server/mod.rs:2530`).
    When `st.draining = true`, rejects without inserting any allocation. -/
def TurnServerState.handleAllocate (st : TurnServerState) (nowMs : Nat)
    (client : ClientId) (ttlMs : Nat) : TurnServerState × AllocateOutcome :=
  if st.draining then
    (st, .rejectedDraining)
  else if st.hasActiveAlloc nowMs client then
    (st, .rejectedDuplicate)
  else
    let alloc : Allocation := { client, expiresAtMs := nowMs + ttlMs }
    ({ st with allocations := alloc :: st.allocations }, .created)

/-- Handles an RFC 8656 `Refresh` request for an existing allocation (allowed even while
    draining so in-flight calls suffer zero interruption). -/
def TurnServerState.handleRefresh (st : TurnServerState) (nowMs : Nat)
    (client : ClientId) (newTtlMs : Nat) : TurnServerState × Bool :=
  if st.hasActiveAlloc nowMs client then
    let allocs' := st.allocations.map (fun a =>
      if a.client == client && nowMs < a.expiresAtMs then
        { a with expiresAtMs := nowMs + newTtlMs }
      else
        a)
    ({ st with allocations := allocs' }, true)
  else
    (st, false)

/-- **Headline Theorem 4 (`draining_never_creates_allocation`)**:
    When `st.draining = true`:
    1. `handleAllocate` returns `.rejectedDraining` and leaves `st.allocations` untouched.
    2. Existing unexpired allocations remain active and refreshable via `handleRefresh`. -/
theorem draining_never_creates_allocation (st : TurnServerState) (hdrain : st.draining = true)
    (nowMs : Nat) (client : ClientId) (ttlMs : Nat) :
    st.handleAllocate nowMs client ttlMs = (st, .rejectedDraining) ∧
    (st.handleAllocate nowMs client ttlMs).1.allocations = st.allocations ∧
    ∀ existingClient newTtlMs,
      st.hasActiveAlloc nowMs existingClient = true →
      newTtlMs > 0 →
      (st.handleRefresh nowMs existingClient newTtlMs).2 = true ∧
      (st.handleRefresh nowMs existingClient newTtlMs).1.hasActiveAlloc nowMs existingClient = true := by
  refine ⟨?_, ?_, ?_⟩
  · unfold TurnServerState.handleAllocate; simp [hdrain]
  · unfold TurnServerState.handleAllocate; simp [hdrain]
  · intro existingClient newTtlMs hactive hpos
    unfold TurnServerState.handleRefresh
    simp only [hactive, ↓reduceIte, true_and]
    unfold TurnServerState.hasActiveAlloc at hactive ⊢
    rw [List.any_eq_true] at hactive ⊢
    rcases hactive with ⟨a, ha, hpred⟩
    refine ⟨{ a with expiresAtMs := nowMs + newTtlMs }, ?_, ?_⟩
    · rw [List.mem_map]
      refine ⟨a, ha, ?_⟩
      simp [hpred]
    · simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hpred ⊢
      exact ⟨hpred.1, by omega⟩

/-! ## 4. Per-Prefix (`/32` v4, `/64` v6) Unauthenticated Amplification Bound -/

/-- Prefix key for rate limiting unauthenticated STUN/TURN 401 challenges:
    `/32` for IPv4, `/64` network prefix for IPv6. -/
inductive PrefixKey where
  | v4 (addr : UInt32)
  | v6Slash64 (net64 : BitVec 64)
  deriving DecidableEq, Repr

def prefixKeyOf : IpAddr → PrefixKey
  | .v4 ip => .v4 ip
  | .v6 ip => .v6Slash64 (ip.extractLsb' 64 64)

/-- Two IPv6 addresses sharing the same `/64` prefix map to the exact same `PrefixKey`. -/
theorem prefixKeyOf_v6_ignores_host64 (net : BitVec 64) (host1 host2 : BitVec 64) :
    prefixKeyOf (.v6 (net ++ host1)) = prefixKeyOf (.v6 (net ++ host2)) := by
  dsimp only [prefixKeyOf]
  congr 1
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
  have hnot : ¬ (64 + i < 64) := by omega
  simp [hi, hnot]

/-- Per-prefix token bucket bounding unauthenticated challenge responses. -/
structure PrefixBucket where
  burst             : Nat
  rate              : Nat
  maxChallengeBytes : Nat
  tokens            : Nat
  lastRefillSec     : Nat
  emittedChallenges : Nat
  totalBytesSent    : Nat
  deriving DecidableEq, Repr

def PrefixBucket.init (burst rate maxChallengeBytes startSec : Nat) : PrefixBucket :=
  { burst
    rate
    maxChallengeBytes
    tokens := burst
    lastRefillSec := startSec
    emittedChallenges := 0
    totalBytesSent := 0 }

/-- Processes one unauthenticated request arriving at `nowSec` whose challenge response
    would be `challengeBytes` bytes (capped at `maxChallengeBytes`). -/
def PrefixBucket.handleUnauth (b : PrefixBucket) (nowSec challengeBytes : Nat) :
    PrefixBucket × Nat :=
  let elapsed := nowSec - b.lastRefillSec
  let refilled := min b.burst (b.tokens + b.rate * elapsed)
  let newLast := max b.lastRefillSec nowSec
  if refilled ≥ 1 && challengeBytes ≤ b.maxChallengeBytes then
    ({ b with
        tokens := refilled - 1
        lastRefillSec := newLast
        emittedChallenges := b.emittedChallenges + 1
        totalBytesSent := b.totalBytesSent + challengeBytes },
     challengeBytes)
  else
    ({ b with
        tokens := refilled
        lastRefillSec := newLast },
     0)

/-- Runs a sequence of `(nowSec, challengeBytes)` unauthenticated arrivals. -/
def PrefixBucket.runTrace (b : PrefixBucket) : List (Nat × Nat) → PrefixBucket
  | [] => b
  | (t, sz) :: rest => (b.handleUnauth t sz).1.runTrace rest

/-- Potential-function invariant for the per-prefix token bucket starting at `tStart`. -/
def PrefixBucket.Inv (tStart : Nat) (b : PrefixBucket) : Prop :=
  tStart ≤ b.lastRefillSec ∧
  b.tokens ≤ b.burst ∧
  b.emittedChallenges + b.tokens ≤ b.burst + b.rate * (b.lastRefillSec - tStart) ∧
  b.totalBytesSent ≤ b.emittedChallenges * b.maxChallengeBytes

private theorem PrefixBucket.inv_init (burst rate maxBytes tStart : Nat) :
    (PrefixBucket.init burst rate maxBytes tStart).Inv tStart := by
  unfold Inv init
  refine ⟨Nat.le_refl _, Nat.le_refl _, ?_, ?_⟩
  · simp
  · simp

private theorem PrefixBucket.inv_handleUnauth (tStart : Nat) (b : PrefixBucket)
    (hinv : b.Inv tStart) (nowSec challengeBytes : Nat) :
    (b.handleUnauth nowSec challengeBytes).1.Inv tStart := by
  rcases hinv with ⟨ht, htok, hpot, hbytes⟩
  unfold handleUnauth Inv
  dsimp only
  have hnewLastGe : tStart ≤ max b.lastRefillSec nowSec :=
    Nat.le_trans ht (Nat.le_max_left _ _)
  have hrefLeBurst : min b.burst (b.tokens + b.rate * (nowSec - b.lastRefillSec)) ≤ b.burst :=
    Nat.min_le_left _ _
  have hrefLeSum : min b.burst (b.tokens + b.rate * (nowSec - b.lastRefillSec)) ≤
      b.tokens + b.rate * (nowSec - b.lastRefillSec) :=
    Nat.min_le_right _ _
  have helapsed : (b.lastRefillSec - tStart) + (nowSec - b.lastRefillSec) ≤
      max b.lastRefillSec nowSec - tStart := by
    omega
  have hmul : b.rate * (b.lastRefillSec - tStart) + b.rate * (nowSec - b.lastRefillSec) ≤
      b.rate * (max b.lastRefillSec nowSec - tStart) := by
    rw [← Nat.mul_add]
    exact Nat.mul_le_mul_left b.rate helapsed
  by_cases hcond :
      (min b.burst (b.tokens + b.rate * (nowSec - b.lastRefillSec)) ≥ 1 &&
       challengeBytes ≤ b.maxChallengeBytes) = true
  · simp only [hcond, ↓reduceIte]
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
    rcases hcond with ⟨hge1, hsz⟩
    refine ⟨hnewLastGe, by omega, by omega, ?_⟩
    rw [Nat.add_mul, Nat.one_mul]
    omega
  · simp only [hcond, Bool.false_eq_true, ↓reduceIte]
    refine ⟨hnewLastGe, hrefLeBurst, by omega, hbytes⟩

private theorem PrefixBucket.inv_runTrace (tStart : Nat) (b : PrefixBucket)
    (hinv : b.Inv tStart) (evs : List (Nat × Nat)) :
    (b.runTrace evs).Inv tStart := by
  induction evs generalizing b with
  | nil => exact hinv
  | cons ev rest ih =>
      rcases ev with ⟨t, sz⟩
      exact ih (b.handleUnauth t sz).1 (inv_handleUnauth tStart b hinv t sz)

private theorem PrefixBucket.runTrace_lastRefill_le (b : PrefixBucket) (tEnd : Nat)
    (evs : List (Nat × Nat)) (hb : b.lastRefillSec ≤ tEnd)
    (hevs : ∀ ev ∈ evs, ev.1 ≤ tEnd) :
    (b.runTrace evs).lastRefillSec ≤ tEnd := by
  induction evs generalizing b with
  | nil => exact hb
  | cons ev rest ih =>
      rcases ev with ⟨t, sz⟩
      have ht : t ≤ tEnd := hevs (t, sz) (List.Mem.head _)
      have hrest : ∀ e ∈ rest, e.1 ≤ tEnd := fun e he => hevs e (List.Mem.tail _ he)
      have hnext : (b.handleUnauth t sz).1.lastRefillSec ≤ tEnd := by
        unfold handleUnauth
        dsimp only
        split <;> dsimp only <;> omega
      exact ih (b.handleUnauth t sz).1 hnext hrest

/-- **Headline Theorem 5 (`unauth_amplification_bounded`)**:
    Over ANY sequence of unauthenticated requests arriving during `[tStart, tEnd]`
    (`Δt = tEnd - tStart`), the per-prefix (`/32` v4 or `/64` v6) token bucket strictly
    bounds total unauthenticated challenge response bytes to:
    `totalBytesSent ≤ (burst + rate * (tEnd - tStart)) * maxChallengeBytes`. -/
theorem unauth_amplification_bounded (burst rate maxChallengeBytes tStart tEnd : Nat)
    (hle : tStart ≤ tEnd) (evs : List (Nat × Nat))
    (hwindow : ∀ ev ∈ evs, ev.1 ≤ tEnd) :
    let final := (PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs
    final.totalBytesSent ≤ (burst + rate * (tEnd - tStart)) * maxChallengeBytes := by
  dsimp only
  have hinv := PrefixBucket.inv_runTrace tStart
    (PrefixBucket.init burst rate maxChallengeBytes tStart)
    (PrefixBucket.inv_init burst rate maxChallengeBytes tStart) evs
  have hlast := PrefixBucket.runTrace_lastRefill_le
    (PrefixBucket.init burst rate maxChallengeBytes tStart) tEnd evs hle hwindow
  rcases hinv with ⟨_, _, hpot, hbytes⟩
  have hdiff : ((PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs).lastRefillSec - tStart
      ≤ tEnd - tStart := by omega
  have hrate : rate * (((PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs).lastRefillSec - tStart)
      ≤ rate * (tEnd - tStart) := Nat.mul_le_mul_left rate hdiff
  have hemit : ((PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs).emittedChallenges
      ≤ burst + rate * (tEnd - tStart) := by
    have hbEq : ((PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs).burst = burst := by
      clear hpot hbytes hlast hdiff hrate
      suffices ∀ (b : PrefixBucket) (l : List (Nat × Nat)), (b.runTrace l).burst = b.burst by
        exact this _ _
      intro b l
      induction l generalizing b with
      | nil => rfl
      | cons e r ih =>
          rcases e with ⟨t, sz⟩
          have hstep : (b.handleUnauth t sz).1.burst = b.burst := by
            unfold PrefixBucket.handleUnauth; dsimp only; split <;> rfl
          rw [PrefixBucket.runTrace, ih, hstep]
    have hrEq : ((PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs).rate = rate := by
      clear hpot hbytes hlast hdiff hrate hbEq
      suffices ∀ (b : PrefixBucket) (l : List (Nat × Nat)), (b.runTrace l).rate = b.rate by
        exact this _ _
      intro b l
      induction l generalizing b with
      | nil => rfl
      | cons e r ih =>
          rcases e with ⟨t, sz⟩
          have hstep : (b.handleUnauth t sz).1.rate = b.rate := by
            unfold PrefixBucket.handleUnauth; dsimp only; split <;> rfl
          rw [PrefixBucket.runTrace, ih, hstep]
    rw [hbEq, hrEq] at hpot
    omega
  have hmEq : ((PrefixBucket.init burst rate maxChallengeBytes tStart).runTrace evs).maxChallengeBytes
      = maxChallengeBytes := by
    clear hpot hbytes hlast hdiff hrate hemit
    suffices ∀ (b : PrefixBucket) (l : List (Nat × Nat)),
        (b.runTrace l).maxChallengeBytes = b.maxChallengeBytes by
      exact this _ _
    intro b l
    induction l generalizing b with
    | nil => rfl
    | cons e r ih =>
        rcases e with ⟨t, sz⟩
        have hstep : (b.handleUnauth t sz).1.maxChallengeBytes = b.maxChallengeBytes := by
          unfold PrefixBucket.handleUnauth; dsimp only; split <;> rfl
        rw [PrefixBucket.runTrace, ih, hstep]
  rw [hmEq] at hbytes
  exact Nat.le_trans hbytes (Nat.mul_le_mul_right maxChallengeBytes hemit)

end RtciFormal.TurnSecurity
