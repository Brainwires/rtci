//! Known-answer test of the ring provider's X25519MLKEM768 (RustCrypto's `ml-kem` beside ring's
//! X25519; `rtci-crypto/src/providers/ring.rs`).
//!
//! The ML-KEM-768 half against NIST's ACVP vectors for FIPS 203 (the final standard: `ML-KEM.KeyGen`
//! derives `(rho, sigma)` from `G(d || k)`; the earlier intermediate values of the initial public
//! draft, which C2SP/CCTV reproduces, derive them from `G(d)` and do not apply), taken byte for byte
//! from `usnistgov/ACVP-Server` `gen-val/json-files/ML-KEM-keyGen-FIPS203/internalProjection.json`
//! (tgId 2, tcId 26: the key pair expanded from the seed `d || z` has the whole encapsulation
//! key `ek`) and `ML-KEM-encapDecap-FIPS203/internalProjection.json` (tgId 2, tcId 26:
//! encapsulation to `ek` with the randomness `m` gives the whole ciphertext `c` and the shared key
//! `K`; tgId 10, tcId 136: an encapsulation key that fails the section 7.2 modulus check,
//! "noisy linear system values too large"). Decapsulation is checked by the round trip from the seeded key
//! (the ACVP decapsulation vectors give only the expanded decapsulation key, which the provider
//! does not import) and against AWS-LC in `cross_provider.rs`.
//!
//! The X25519 half against RFC 7748 section 6.1 (Alice's and Bob's keys and their shared
//! secret). The hybrid share is `ek || X25519 public key`, the answer `c || X25519 public key`,
//! and the secret `K || X25519 secret` (draft-ietf-tls-ecdhe-mlkem section 3.1).
//!
//! The randomness goes in through the test-support seams: the initiator's 64-byte ML-KEM seed
//! and 32-byte X25519 seed, the responder's 32 bytes `m` and 32-byte X25519 seed.

#![cfg(all(feature = "crypto-ring", feature = "test-support"))]

use rtci_crypto::providers::{
    RingProvider, ring_key_exchange_respond_with_seed, ring_key_exchange_with_seed,
};
use rtci_crypto::{CryptoError, KeyExchangeAlgorithm, RTCCryptoProvider};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// ACVP ML-KEM-keyGen-FIPS203, ML-KEM-768, tcId 26.
const KEYGEN_D: &str = "662f991d44c84d2580dd89393968ec2ddd33b905195c3596ec5293cd714f78cb";
const KEYGEN_Z: &str = "c843f5583d31b7593c28859da3a127764d124352b6a7cc5b87d74ffc22894e05";
/// The encapsulation key of that seed (1184 bytes).
const KEYGEN_EK: &str = concat!(
    "7ca3a46e7b9ac463825e3c21a1d15a8044536999c8150218a945c7e9e3b8fe5ba8c55946be5b3aa071b80b3629077382",
    "58436ecf311139a4906af6a1bd304b9cc34c45191d877642df538dc1048d0909a7a7006c48684881b255fa5c3345288e",
    "1d2b66e2432d4bec25732222b4944b5c0270b5009476366c3390a920300104c6bb6c19bcb8893edbe90958fb8390eb78",
    "31007936c0378b619dc057bb8d8a69c0c6340b2101edf26eef0987106cb5f0b68341780c6bf605a6922cf5116283e838",
    "e4121ccf01cfb6e89e9f1c72b43cc193e89cd715c06d34cd9e0135835132d064a09d016d9d18bae629cc66ca8f7452a6",
    "2dd52de78960499a3d49f1b202a529c2c731041996af9882679955dda014733a05d294b26350348fd622c6174ec57663",
    "0e37403d068c77542870d8777b247811d99ff9b16c34aa1506db88ce25cde10561aba87c74649157173441d565e09715",
    "7cbb8c87174dc8979df99a4092d6a8a32c86fb0c53806330ddb719d590c7b62380f992027728a691597c093b423a601f",
    "077040b94626bb362fdb0319e77a2086638487273bc733ae81aa87f7961d7485181c08a8e24c1f3180bd2c0a14cba47e",
    "a31b728c23887847bb8b0a2015d1b93dac436ca925ffd49ebebbc9f8c18cda35784a37a018f68fe4b51479b51eb5a1a9",
    "eb030bfa1124972746193b27bf3a9a937c3d9bd8727333c4be70b5ff9838f9ab5fb23aba54b3ac3a6a3965cc8208614a",
    "57116e61439f25265ad0023e38f8c8568c5d24c372f649506351aab814028a82016a2c8fbc8c018dfb0cc8703a18d823",
    "8a43a58d68a82b5489a5031a84c5aad81bb6386435c8255041db2df1c891133434c7d09bd276b773a436aa548d481566",
    "5f388d65f15426d76fdaa454d675b634d253cb7bc18292717a4720e0fb221231a65ae01b6d311e9332c1df98a6b96c85",
    "191753374721135b04d9a65b5f3c35f432235c25cc4f59502deb322378b5ab6733bc581478d00b3fc06fe3e47aae48ce",
    "12f02495d82a9c115b0e1291354a074b9232d72b2aa886c082b08c93955559ac28354470b71251f74644f36683a0384a",
    "bd317fc95a4412d52c56613e3125b7a5a89ceecab59cd480e2d7a15c1273b259156d461bba1a17b2ac30c6a7a97abaa7",
    "f0c51908559a10430766712185683541b769e6739ba0b56606266e64a31a94995a02b75a39b0ab8a5a51e718978ef289",
    "89a85f49c2aae3877389e34346e1220e463437a62e2df879c529315e31afa85c788928109a13a30ffb7bd29c5d89f67b",
    "878946ef39ac4191550a52b75013150e5349229805273a85d404246cc7397194516bb13362029d422a522e237c6776ac",
    "a512b489408ea9d8b71ba00903a08eb4b548f75b1524cb4d6219799533af29a6adbba33ec07c7056539d3b135695c51a",
    "f7182f80ca6b6de922d2b2c5ffb34c2da5aadaaab6a4dcb34125af5f186828d35f5ccab6d793a6aa355f9f3351074771",
    "be70bfcb07371e2316ba411170344f8c9bb861d754fd61b5fa198f35ecb33da58b3d231d602bc6d3a50e0db380f13451",
    "3e2cb66655616914870a6c7b7a357f6f6b73dc8c208bab99057b1eb7eb6f00d57813c34acc88b4a353b8308cc2790c4f",
    "c6c1338d98a84c6295b0e93dff4e20e74771130bd4be793164992e1b51e46c07",
);

/// ACVP ML-KEM-encapDecap-FIPS203, ML-KEM-768 encapsulation, tcId 26.
/// The encapsulation key encapsulated to (1184 bytes).
const ENCAPS_EK: &str = concat!(
    "018a1fc1e2bd2c86099ca1558111661dfc88832419cbeb09e5353c0d210fe7b8460807938f694247b9ab59f302410884",
    "8586ad27e376fc4abca36a300463015b470e819abd6da451a00ca1a4ca85fdab1c348b0640c03f64225e475957e515c2",
    "091c4c7b7c0307662a734cc9c39a6dbf3085a7a671cbc45e4124560d4b9acef99bcbf4364fb59ef725bf7e68c41cc52d",
    "df788ab70c08bcb8723442484bdb4ead3863a3ccc385c83d466aac1920a825c1208384059fac353516cd259cba5bb13f",
    "8052ca89c4c8cf032906442d623c3fad02112a176576dc0af3c2b0f52cb33d69178d09ceba52a641c87b21338c66f1b0",
    "f8c7a39ce46a4c33047f0a5d0f34b3857461dc073e3b4c8e73e453c8e09f9c2b283d349e304c8d1f4a73b45026b8477e",
    "217a0ba28669410b913928ccdb03aefd0c8b4ae5c8c4165e1802c334d68f53f5bfd86aa1ef432e83b8ab34157a27e782",
    "37c81ba70c8ed21827fe2849c5271f443218b112b4fec66095b74a64cba9a9c07713fcc646025787182d03589e209a5e",
    "b671833bea59f6493fa4643393e34579e88aed44c5bb77c9fd6b8f4e214227f825f8e22135530d94c19ec309509da094",
    "f9b3a9272117617132d0f16c7d78bb56145b3bd26be33ac68379a4ef81bf348bc6f4f9178c4a85411b5cebcc02de10c0",
    "db133b2b64c96154b4ce48bb77acb130f3005f90810e4a8c02ca81a9178a19d81cd3a120920088b18322962980a0c376",
    "7d49a5b29313e8c65875675774f5b34c2a2a03ac2ab11595eae43e1d2c3d5fc753da454cfbca3601aba7a130cff84a6e",
    "a82526fda8c2e267a39e054ce43167e3b7a90b6088646c786e0a3c0d4a4e0d24279ca857f0539ede0a2536acbd1fe25d",
    "b105a174babb2f5b462ef05b4b61818db60d261a95737b0659c376d2589f787a1f5187cea0d44578192829ac8cb9089d",
    "d5d95e03388e86600294869a88b8583c49c3013a7a9012997aa31441409a64c611541c3e70b55d28fa83dd4b6d02ab33",
    "14724fb2b60b38f5cdb6f647ec067c80697b8bf1b7f0ab8753919d90b24966497d2e46b6952966cfbca43296ba4ed215",
    "14f991aef705a39a02efe86d1dc547622c48176716565036ff54923758218ec0872fa0643382a3fe5392cb326b47bcc1",
    "3d5a16956c93330b44f4345314b5c80adc00e3427ba3a62b39e5579781591f71925c7bbe246a0aae119b1865751feb27",
    "d280bd316013002496b9f7929869b308f76cc5590a96f54bb0dac28a323831a251b2e65da3415272e91bb03453b71275",
    "beec997318b08c327248208a9d7ba3d8e94d5f31c1f4f0476dc48ad5473fb6662243d71c9939926d6783f774bd723718",
    "8b0b585b4315fa209b2e78980ff8586372cb926a0ed97a018ad1c3e0820abbb05d97e6cf7f42b160d874e27037163a62",
    "9d2b1e84851cee2793720113faf8b79fa3abf232448b71cba6e931120bceaa1363fb678985a20802bc6fb5a2c846ba1c",
    "404cbe0a1b9da6c482b00a288df11d47c906aec63281b170e775bc7555a50f49c8cae3698bb372a447242ac22a836cc4",
    "519b7b53ba1ec02b583a4320f39a4ee2ac80da994e989c8c88891c22c720c2e700d8a43d859a1c302b58ba31a8c0e0ab",
    "cbbbb57626cb6aea0f9898c3d99d7754bdaea7c07b21f23b899db09539e4a021",
);

const ENCAPS_M: &str = "e6fdbf2bfa64beeac0fc8b546bdf79004a222e0aa372258f1f403246603258de";
/// The ciphertext (1088 bytes).
const ENCAPS_C: &str = concat!(
    "b26b4fcf8bcbf9aee36bfaf926ac32a522a4e9ce680d0366ae865c2c071b616e39e66578bcd3860ca2d795a30b475174",
    "aca79c56c21537dc90c6300a00aea3c0c30eb6ef6e12c0e2582abc6d77a4d6605bb8e4d35964dddaccb63df17f74b0b6",
    "61d9f91f4352df971570cfc4fea3a9d76eae7dd26d1c46ccde21b9f3269c961bfcc6fc0a01a254e1fb5362b35093651b",
    "941d46dd0d444b50beeda4a818531c82aaa961eebb0bca85c2269732838ffd983be669b27d4a0f863418b7d89167a428",
    "0134b3c1dc00dcd9d6cfa8a6ae4af67fcaa5e9895fd2aeb8ef52e3512ca4d4493257d05d1451f433d7c6614509293063",
    "c8fa51184e146a7ace7369f6b3f8c664fcc46dbed63fa05f7a69dd0c3e4fea3c22973f27d8d132ff4db35374d1616312",
    "9a132a76f5707d7fa8616b918359efdbb18520b5386fd8013cc3806aa5926274e07b308bf59237bb8c6b03cf4e3454eb",
    "6261097b62cbe216d13b59a58c489089583f522b369f1b55a467bd58939112849ffff2ca0ecc5a2ba2e1d2ac40d72e65",
    "a9ae0b14ae1d68041ba439fd503b7a15c40178a8ba5b2dde679c2951c43e991e111a92324c34acf1a1d6f39c89ae9b49",
    "2d91a068b24d7153c12f9516141b67dc8670b7c6736e1347834080ad65c5451b1f2caefcb8aa5d39351a7548913b8186",
    "d64a86df5d49be7aba47d74567b9c35fc325207924c5724578b9c10d03c4e00debb7bfc7e6d62cefd473060c9fcc9fc8",
    "fee09c0ef9ad6db29f936f74d709de94c6ec90b5b066d1bb70b2d9825f6bf43bc24f69a83dc053f6b0bf7abe75f984b4",
    "75fe26c26593bbd6f8c0d97dca749c0ec7aa9c936e8eebdbf82c9a4f3657d740200b90dc6a618481d424014c979d01a3",
    "fa9f8396ea9c680ddf2304e4d3587b66990aa96aafd2a5501b47d47992b205da6584d61c4e026e8ff67cd58234e60a65",
    "fb5638ce2aa21a0318622ef94911d974acadbe92ff6eb1e3863db3acdc520c3e3f94cc4c92d0704347713f25534ccf05",
    "46a22848bb665a6289400fa7220b5364c236445e51c89e26b0acfa601a803dc99ce29f788048fac3e72c26ab704c6f65",
    "e3b8483e5a51fe4df0a63932f0387bce25e19534acb766938cc25350341bbe047351dc5c2f1c472aafa5b2a97fc3974a",
    "2e01a11fd484929a06702710ebdeaf0ff8cf0fac6203132eb3d39d2b3d2efc97256ce63fa62da2ccd47a5891b056a703",
    "d46d9a9d132c941ed15189789286fc6dd8f94545b029191fc3ac61bd9d94213532d798a7e8086c353bd9fc34be222cfe",
    "227f042db86051a1829a8abaaab3822717600b6f2cf2c4e723572fc4978c6df47121846500364f95d0eb3cd76ba3ad39",
    "8eede03c72c50c0ffde622f8082dd0af53f595b76a37b826fe1b8bf715c1567ff6d93ff52fb592893abddbad6a2a08f2",
    "513ff6b7f816c6b6823a6819771c601731dc5a8a2fbe788b4db1bdd6512822db75876df5d029f87eafaec05cc9c464e6",
    "2ed8da59a22d6d7bf90c3ce147be22ffa6548d28dad1275b0aba8535354daa3d",
);

const ENCAPS_K: &str = "35ef26ba6059871449db4367b76aac203869e75362f6e6af7864af6e0de22c88";
/// ACVP ML-KEM-encapDecap-FIPS203, ML-KEM-768 encapsulationKeyCheck, tcId 136: not a valid
/// encapsulation key ("noisy linear system values too large": a coefficient at or above q).
const INVALID_EK: &str = concat!(
    "02cd7f23db2c74269465e32ef2442ec7fc3e8cf67c15f33fac6c75d3963812aba528d0852e327a12826819f69ec75b8f",
    "6ef7353eeb9d1493a12021243f71309dd589ae04743ee213a4638f9c4167994144e2107e7dc35125264423f278dbb257",
    "eb309b8c6cc40904b25114ae78d347e15b7e0ec020dac4081ca29a84704b9e005aa74506e47716f9b6b18ae7241b6037",
    "48d5b1c06a922f0bd04b909da54549929414e687a2403bc58e2b934e3b2bf40a1092ec2a6a2c4bde1573bd60727641af",
    "9eb270a0ac22a6b391dcb45251980aecc76de9dcca91e0bc795782cd8246bfb743653607ced104754384a0381cf84650",
    "1112b01ad7b8a562bcc14874217ab6c69159a0ba8c41acb50b9a0414f61e42f1868a7badfab7a4f2f6407988b368b692",
    "8213a78b66b5e9e087fd230e4070ae59321249827c4d88b47ec0a4e2c39552b6b9613c3c19895b67f15505a18119b053",
    "66368f07c152d3551aff9442a81a2f01c39b2dac0b0fea04de596232d45e77d706e209b27e3525066a1a43153f5c5ac5",
    "fd20140be0bcc1280c1af7aa2c4a4f239a61b2f47d3131583790bec698cec0239e345396ba40b3c5f25d4f2aafb40c0a",
    "94eb058bf4335b8b68adc469b5b2a3d9558fe08439607c317911bde005b4b65685ebd28f596044c53a799d0667c9d650",
    "96c5b806672c7b765c5313510e34607c7004a7ca1dbc51166a9b4dc6a9257845394a105321d61533a565a25c8fb30200",
    "ca816e8b05181860cc74f619fcf0200ac852bc78a8b84ba0e9075e2c8853496a4a22a3b0fee6882ea586605244bc8a1f",
    "0a7213a9277d3f848b0077783654c9014260107b0df7a5c86888c2eae59ef4917538bb1f7640c7d53795fba249587a96",
    "4d094f1acc48852c28d746722ca75db8da8611a26739a2c433bc3b4f130f58cab189a5122c8c6af67ccbeb2554cba7aa",
    "265c8ca85c485bf434bf1a861fd37b73e9cdf2bc3487740d9a02139957852ccb327b932a8a965a1d164ab2a44c56a117",
    "a9516f14ab41e067afa57367e0dc6b8bba9c8aa446cf0940fcba77c19741aa94c461aa2913e2aefe86ab3dac595f343e",
    "279a78842139ea431b652931ecd35183e9bde6f3c348963430bb73107815dcc293bbb7755b40cfc504ac383ba892269b",
    "3ad78c965a4bdef0940c5a0e5c88a7d0e4365bbbcede395b1d5b8fc41026b211346cbab6f416b263b54e12a5759ffb90",
    "1e441df794ab7368c4fb07c6cd0c5351ca94177c8ea025a88175162d1c3232804b97f9325c487b14c753f23238a2d446",
    "11a89e44e16eb39a3fe0f3787831a40ec6b6b3d0134d4773a7f484bbd8849ce2ab95f01ec5551dbfd11384cb0a2a4b04",
    "95804f38691a07f85bcce148cb64877136cbd34994ebec4376504619146454b9b4f0758c9aa174f004bcf0db59da2a0a",
    "d115ac71d68e171a6d1dc6370c8622d8063653e4190f6090642c4fea433b11893584c57d86ab40d89778069b41bd6a91",
    "2f9b82b45a3228b740447216071903ca57acf8322ca38c7a148cb50e6661de3bab27d086c8b982b9c78b8a3b654bf70d",
    "ded675faeba73fc563a94402921b428a2a7cf848754850178a64194fa9b4dadb8cbfd79c03476dd72a9a467729ae8ca2",
    "135b9a4393b131d8e029ff9351c170c24e75d2ff2d80a1ee6a3475136361e1aa",
);

/// RFC 7748 section 6.1.
const ALICE_PRIVATE: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const ALICE_PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const BOB_PRIVATE: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const BOB_PUBLIC: &str = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";
const X25519_SHARED: &str = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";

const HYBRID: KeyExchangeAlgorithm = KeyExchangeAlgorithm::X25519MlKem768;

#[test]
fn the_ring_hybrid_key_exchange_matches_the_fips_203_and_rfc_7748_vectors() {
    // Key generation: the seed `d || z` gives the whole `ek`, and the X25519 seed its public key.
    let initiator_seed = [hex(KEYGEN_D), hex(KEYGEN_Z), hex(ALICE_PRIVATE)].concat();
    let initiator = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    let share = initiator.public_key().to_vec();
    assert_eq!(share.len(), 1184 + 32);
    let (ek, x25519) = share.split_at(1184);
    assert_eq!(
        ek,
        &hex(KEYGEN_EK)[..],
        "ek, FIPS 203 ML-KEM-768 (ACVP keyGen)"
    );
    assert_eq!(x25519, &hex(ALICE_PUBLIC)[..], "RFC 7748 section 6.1");

    // Encapsulation: to the vector's `ek` with its `m` gives the whole `c` and `K`; the X25519
    // half of the answer is Bob's key and the secret ends in the RFC 7748 shared secret.
    let peer_share = [hex(ENCAPS_EK), hex(ALICE_PUBLIC)].concat();
    let responder_seed = [hex(ENCAPS_M), hex(BOB_PRIVATE)].concat();
    let (answer, responder_secret) =
        ring_key_exchange_respond_with_seed(HYBRID, &peer_share, &responder_seed)
            .expect("the answer");
    assert_eq!(answer.len(), 1088 + 32);
    let (c, x25519) = answer.split_at(1088);
    assert_eq!(
        c,
        &hex(ENCAPS_C)[..],
        "c, FIPS 203 ML-KEM-768 (ACVP encapsulation)"
    );
    assert_eq!(x25519, &hex(BOB_PUBLIC)[..], "RFC 7748 section 6.1");
    let expected_secret = [hex(ENCAPS_K), hex(X25519_SHARED)].concat();
    assert_eq!(
        responder_secret.as_ref(),
        &expected_secret[..],
        "K (FIPS 203) || the X25519 secret (RFC 7748)"
    );

    // Decapsulation: the seeded key completes an answer to its own share to the responder's
    // secret, whose X25519 half is the RFC 7748 secret again.
    let (answer, responder_secret) =
        ring_key_exchange_respond_with_seed(HYBRID, &share, &responder_seed).expect("the answer");
    let initiator_secret = initiator.complete(&answer).expect("the initiator's secret");
    assert_eq!(initiator_secret.as_ref(), responder_secret.as_ref());
    assert_eq!(&initiator_secret.as_ref()[32..], &hex(X25519_SHARED)[..]);
    assert_ne!(&initiator_secret.as_ref()[..32], &hex(ENCAPS_K)[..]);

    // The same seeds give the same shares: the seams are deterministic, so the vectors above
    // test the computation and not the randomness.
    let again = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    assert_eq!(again.public_key(), &share[..]);
}

/// FIPS 203 section 7.2, the encapsulation key check: a key with a coefficient at or above q
/// (3329) is refused before anything is encapsulated to it: ACVP's invalid key, and a valid key
/// with its first coefficient (the low 12 bits of the first two bytes) set to 0xfff. A seed of
/// the wrong length is refused by the seams.
#[test]
fn the_ring_hybrid_responder_refuses_an_encapsulation_key_that_fails_the_modulus_check() {
    // Through the provider (the seams' fixed randomness must be used up, and nothing is drawn
    // for a share refused by the check).
    let provider = RingProvider::new();
    let invalid = [hex(INVALID_EK), hex(ALICE_PUBLIC)].concat();
    assert!(matches!(
        provider.crypto().key_exchange_respond(HYBRID, &invalid),
        Err(CryptoError::InvalidPublicKey)
    ));
    let mut altered = [hex(KEYGEN_EK), hex(ALICE_PUBLIC)].concat();
    altered[0] = 0xff;
    altered[1] = 0xff;
    assert!(matches!(
        provider.crypto().key_exchange_respond(HYBRID, &altered),
        Err(CryptoError::InvalidPublicKey)
    ));
    // The positive control: the unaltered key is answered.
    let valid = [hex(KEYGEN_EK), hex(ALICE_PUBLIC)].concat();
    assert!(
        provider
            .crypto()
            .key_exchange_respond(HYBRID, &valid)
            .is_ok()
    );

    let initiator_seed = [hex(KEYGEN_D), hex(KEYGEN_Z), hex(ALICE_PRIVATE)].concat();
    assert!(matches!(
        ring_key_exchange_with_seed(HYBRID, &initiator_seed[..95]),
        Err(CryptoError::InvalidPrivateKey)
    ));
    assert!(matches!(
        ring_key_exchange_respond_with_seed(HYBRID, &valid, &[0; 63]),
        Err(CryptoError::InvalidPrivateKey)
    ));
}

/// The hybrid's classical component (`ActiveKeyExchange::classical_component`,
/// `complete_classical_component`), which a TLS 1.3 client offers as an X25519 share of its own
/// beside the hybrid's, with the same key (draft-ietf-tls-hybrid-design section 3.2): X25519
/// and the last 32 bytes of the share (Alice's public key of RFC 7748 section 6.1 from her
/// seed), and completing it alone with Bob's public key gives the RFC 7748 shared secret, 32
/// bytes. Not a point (the wrong length) is refused.
#[test]
fn the_ring_hybrid_classical_component_is_its_x25519_half() {
    let initiator_seed = [hex(KEYGEN_D), hex(KEYGEN_Z), hex(ALICE_PRIVATE)].concat();
    let initiator = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    let (algorithm, share) = initiator
        .classical_component()
        .expect("a classical component");
    assert_eq!(algorithm, KeyExchangeAlgorithm::X25519);
    assert_eq!(share, &hex(ALICE_PUBLIC)[..], "RFC 7748 section 6.1");
    assert_eq!(share, &initiator.public_key()[1184..]);
    let secret = initiator
        .complete_classical_component(&hex(BOB_PUBLIC))
        .expect("the X25519 secret");
    assert_eq!(
        secret.as_ref(),
        &hex(X25519_SHARED)[..],
        "RFC 7748 section 6.1"
    );

    let initiator = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    assert!(matches!(
        initiator.complete_classical_component(&[9; 31]),
        Err(CryptoError::InvalidPublicKey)
    ));

    // A plain X25519 exchange is not a hybrid: no classical component, and completing one is
    // refused.
    let plain = RingProvider::new()
        .crypto()
        .start_key_exchange(KeyExchangeAlgorithm::X25519)
        .expect("X25519");
    assert!(plain.classical_component().is_none());
    assert!(matches!(
        plain.complete_classical_component(&hex(BOB_PUBLIC)),
        Err(CryptoError::UnsupportedAlgorithm(_))
    ));
}
