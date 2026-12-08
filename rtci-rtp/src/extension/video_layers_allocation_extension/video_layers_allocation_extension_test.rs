use super::*;
use bytes::{Bytes, BytesMut};

fn layer(stream: u8, sid: u8, kbps: &[u64]) -> SpatialLayer {
    SpatialLayer {
        rtp_stream_index: stream,
        spatial_id: sid,
        target_bitrate_kbps_per_temporal_layer: kbps.to_vec(),
        ..Default::default()
    }
}

fn with_resolution(mut l: SpatialLayer, width: u16, height: u16, fps: u8) -> SpatialLayer {
    l.width = width;
    l.height = height;
    l.frame_rate_fps = fps;
    l
}

fn write(allocation: &VideoLayersAllocation) -> Bytes {
    let mut out = BytesMut::zeroed(allocation.marshal_size());
    let n = allocation.marshal_to(&mut out).expect("a valid allocation");
    assert_eq!(n, out.len(), "marshal_size is what is written");
    out.freeze()
}

fn parse(bytes: &[u8]) -> Result<VideoLayersAllocation> {
    VideoLayersAllocation::unmarshal(&mut Bytes::copy_from_slice(bytes))
}

// vector-set libwebrtc-vla: 10 cases
/// The ten cases of libwebrtc's `rtp_video_layers_allocation_extension_unittest.cc`, each with the
/// allocation the test builds. libwebrtc's round-trip tests assert no bytes; the bytes here are
/// the layout of `docs/native-code/rtp-hdrext/video-layers-allocation00/README.md` worked out by
/// hand for each allocation (header `RID|NS|sl_bm`, the per-stream bitmasks when they differ, two
/// bits of temporal layer count per spatial layer, LEB128 kbit/s, then width-1, height-1 and the
/// frame rate), and the two raw cases (`DiscardsOverLargeDataRate`, `DiscardsInvalidHeight`) are
/// libwebrtc's own bytes.
#[test]
fn libwebrtc_unittest_cases_write_the_readme_layout_and_parse_back() {
    // WriteEmptyLayersAllocationReturnsTrue, CanWriteAndParseLayersAllocationWithZeroSpatialLayers,
    // WriteEmptyAllocationCanHaveAnyRtpStreamIndex: an empty allocation is the single byte 0,
    // whatever its RID, and reads back with the resolution marked valid and RID 0.
    let empty = VideoLayersAllocation {
        rtp_stream_index: 0,
        resolution_and_frame_rate_is_valid: true,
        active_spatial_layers: vec![],
    };
    assert_eq!(&write(&empty)[..], &[0x00]);
    assert_eq!(parse(&[0x00]).unwrap(), empty);
    let any_rid = VideoLayersAllocation {
        rtp_stream_index: 1,
        ..Default::default()
    };
    assert_eq!(&write(&any_rid)[..], &[0x00]);

    let cases: Vec<(&str, VideoLayersAllocation, Vec<u8>)> = vec![
        (
            "CanWriteAndParse2SpatialWith2TemporalLayers",
            VideoLayersAllocation {
                rtp_stream_index: 1,
                resolution_and_frame_rate_is_valid: false,
                active_spatial_layers: vec![layer(0, 0, &[25, 50]), layer(1, 0, &[100, 200])],
            },
            // RID 1, NS 1, sl_bm 0001 (the same for both streams); #tl 1,1; 25 50 100 200.
            vec![0x51, 0x50, 0x19, 0x32, 0x64, 0xc8, 0x01],
        ),
        (
            "CanWriteAndParseAllocationWithDifferentNumerOfSpatialLayers",
            VideoLayersAllocation {
                rtp_stream_index: 1,
                resolution_and_frame_rate_is_valid: false,
                active_spatial_layers: vec![
                    layer(0, 0, &[50]),
                    layer(1, 0, &[100]),
                    layer(1, 1, &[200]),
                ],
            },
            // sl_bm 0: masks 0001 0011 follow in one byte.
            vec![0x50, 0x13, 0x00, 0x32, 0x64, 0xc8, 0x01],
        ),
        (
            "CanWriteAndParseAllocationWithSkippedLowerSpatialLayer",
            VideoLayersAllocation {
                rtp_stream_index: 1,
                resolution_and_frame_rate_is_valid: false,
                active_spatial_layers: vec![layer(0, 0, &[50]), layer(1, 1, &[200])],
            },
            vec![0x50, 0x12, 0x00, 0x32, 0xc8, 0x01],
        ),
        (
            "CanWriteAndParseAllocationWithSkippedRtpStreamIds",
            VideoLayersAllocation {
                rtp_stream_index: 2,
                resolution_and_frame_rate_is_valid: false,
                active_spatial_layers: vec![layer(0, 0, &[50]), layer(2, 0, &[200])],
            },
            // NS 2: three streams, so two bytes of masks (0001 0000, 0001 0000).
            vec![0xa0, 0x10, 0x10, 0x00, 0x32, 0xc8, 0x01],
        ),
        (
            "CanWriteAndParseAllocationWithDifferentNumerOfTemporalLayers",
            VideoLayersAllocation {
                rtp_stream_index: 1,
                resolution_and_frame_rate_is_valid: false,
                active_spatial_layers: vec![layer(0, 0, &[25, 50]), layer(1, 0, &[100])],
            },
            vec![0x51, 0x40, 0x19, 0x32, 0x64],
        ),
        (
            "CanWriteAndParseAllocationWithResolution",
            VideoLayersAllocation {
                rtp_stream_index: 1,
                resolution_and_frame_rate_is_valid: true,
                active_spatial_layers: vec![
                    with_resolution(layer(0, 0, &[25, 50]), 320, 240, 8),
                    with_resolution(layer(1, 1, &[100, 200]), 640, 320, 30),
                ],
            },
            // ... then 319, 239, 8 and 639, 319, 30.
            vec![
                0x50, 0x12, 0x50, 0x19, 0x32, 0x64, 0xc8, 0x01, 0x01, 0x3f, 0x00, 0xef, 0x08, 0x02,
                0x7f, 0x01, 0x3f, 0x1e,
            ],
        ),
    ];
    for (name, allocation, bytes) in &cases {
        assert!(allocation.is_valid(), "{name}");
        assert_eq!(&write(allocation)[..], &bytes[..], "{name}: written");
        assert_eq!(&parse(bytes).unwrap(), allocation, "{name}: parsed");
    }

    // DiscardsOverLargeDataRate: libwebrtc's bytes; three spatial layers, ten LEB128 values, the
    // first of which is far above 1 000 000 kbit/s.
    let over_large = [
        0x4b, 0xf6, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xcb, 0x78, 0xeb, 0x8d, 0xb5, 0x31,
    ];
    assert!(parse(&over_large).is_err());

    // DiscardsInvalidHeight: one layer 320x240 at 8 fps; with the height bytes set to 0xffff the
    // height (65535 + 1) wraps to 0 and the allocation is refused.
    let one = VideoLayersAllocation {
        rtp_stream_index: 0,
        resolution_and_frame_rate_is_valid: true,
        active_spatial_layers: vec![with_resolution(layer(0, 0, &[25, 50]), 320, 240, 8)],
    };
    let mut bytes = write(&one).to_vec();
    assert_eq!(
        bytes,
        vec![0x01, 0x40, 0x19, 0x32, 0x01, 0x3f, 0x00, 0xef, 0x08]
    );
    assert_eq!(parse(&bytes).unwrap(), one);
    let n = bytes.len();
    bytes[n - 3] = 0xff;
    bytes[n - 2] = 0xff;
    assert!(parse(&bytes).is_err());
}

/// What a parse refuses beyond libwebrtc's cases: an empty element, an element that ends in
/// the masks, the counts or the bitrates, trailing bytes that are not five per layer, a LEB128
/// value without its last byte, and a RID past the last stream.
#[test]
fn truncated_and_inconsistent_elements_are_refused() {
    assert!(parse(&[]).is_err());
    // sl_bm 0 with two streams: the mask byte is missing.
    assert!(parse(&[0x10]).is_err());
    // No temporal layer count byte.
    assert!(parse(&[0x01]).is_err());
    // No bitrate.
    assert!(parse(&[0x01, 0x00]).is_err());
    // A LEB128 value whose continuation never ends.
    assert!(parse(&[0x01, 0x00, 0x80]).is_err());
    // Four trailing bytes for one layer (five are a resolution).
    assert!(parse(&[0x01, 0x00, 0x10, 1, 2, 3, 4]).is_err());
    // RID 1 with one stream.
    assert!(parse(&[0x41, 0x00, 0x10]).is_err());
    // The same element with RID 0 is fine: one layer, one temporal layer, 16 kbit/s.
    let ok = parse(&[0x01, 0x00, 0x10]).unwrap();
    assert_eq!(ok.active_spatial_layers, vec![layer(0, 0, &[16])]);
    assert!(!ok.resolution_and_frame_rate_is_valid);
}

/// The writer refuses what libwebrtc's writer asserts against: unsorted layers, a stream or
/// spatial id of 4, no or five temporal layers, a zero width with resolutions, a RID past the
/// last stream.
#[test]
fn invalid_allocations_are_not_written() {
    let base = VideoLayersAllocation {
        rtp_stream_index: 0,
        resolution_and_frame_rate_is_valid: false,
        active_spatial_layers: vec![layer(0, 0, &[10])],
    };
    assert!(base.is_valid());
    let mut buf = [0u8; 64];
    let invalid = [
        VideoLayersAllocation {
            active_spatial_layers: vec![layer(1, 0, &[10]), layer(0, 0, &[10])],
            rtp_stream_index: 0,
            ..base.clone()
        },
        VideoLayersAllocation {
            active_spatial_layers: vec![layer(4, 0, &[10])],
            ..base.clone()
        },
        VideoLayersAllocation {
            active_spatial_layers: vec![layer(0, 4, &[10])],
            ..base.clone()
        },
        VideoLayersAllocation {
            active_spatial_layers: vec![layer(0, 0, &[])],
            ..base.clone()
        },
        VideoLayersAllocation {
            active_spatial_layers: vec![layer(0, 0, &[1, 2, 3, 4, 5])],
            ..base.clone()
        },
        VideoLayersAllocation {
            resolution_and_frame_rate_is_valid: true,
            ..base.clone()
        },
        VideoLayersAllocation {
            rtp_stream_index: 1,
            ..base.clone()
        },
    ];
    for allocation in invalid {
        assert!(!allocation.is_valid(), "{allocation:?}");
        assert!(allocation.marshal_to(&mut buf).is_err(), "{allocation:?}");
    }
}

/// Five layers take two bytes of temporal layer counts, the fifth's in the high bits of the
/// second; three simulcast streams of one spatial layer each, the shape Chrome sends for
/// simulcast; the stream bitrates an SFU reads.
#[test]
fn five_layers_and_a_three_stream_simulcast_allocation() {
    let five = VideoLayersAllocation {
        rtp_stream_index: 0,
        resolution_and_frame_rate_is_valid: false,
        active_spatial_layers: vec![
            layer(0, 0, &[1]),
            layer(0, 1, &[2, 3]),
            layer(1, 0, &[4]),
            layer(1, 1, &[5, 6, 7]),
            layer(2, 0, &[8, 9, 10, 11]),
        ],
    };
    let bytes = write(&five);
    // Masks 0011 0011 / 0001 0000 (NS 2: two bytes), counts 00 01 00 10 | 11 000000.
    assert_eq!(&bytes[..5], &[0x20, 0x33, 0x10, 0x12, 0xc0]);
    assert_eq!(parse(&bytes).unwrap(), five);

    let simulcast = VideoLayersAllocation {
        rtp_stream_index: 2,
        resolution_and_frame_rate_is_valid: true,
        active_spatial_layers: vec![
            with_resolution(layer(0, 0, &[60, 90, 120]), 320, 180, 30),
            with_resolution(layer(1, 0, &[200, 300, 400]), 640, 360, 30),
            with_resolution(layer(2, 0, &[900, 1300, 1700]), 1280, 720, 30),
        ],
    };
    let bytes = write(&simulcast);
    assert!(bytes.len() > 16, "two-byte header extension territory");
    let parsed = parse(&bytes).unwrap();
    assert_eq!(parsed, simulcast);
    assert_eq!(parsed.stream_bitrate_kbps(0), Some(120));
    assert_eq!(parsed.stream_bitrate_kbps(2), Some(1700));
    assert_eq!(parsed.stream_bitrate_kbps(3), None);
    assert_eq!(parsed.layers_of_stream(1).count(), 1);
}

#[test]
fn the_uri_is_libwebrtcs() {
    assert_eq!(
        VIDEO_LAYERS_ALLOCATION_URI,
        "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00"
    );
    assert_eq!(
        crate::extension::VIDEO_LAYERS_ALLOCATION_URI,
        VIDEO_LAYERS_ALLOCATION_URI
    );
}
