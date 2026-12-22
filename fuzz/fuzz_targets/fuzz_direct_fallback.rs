#![no_main]

use libfuzzer_sys::fuzz_target;
use od_proto::direct::{DirectSecurity, DirectTransfer, TransferCapabilities};
use od_proto::direct_receiver::{DirectReceiver, DirectReceiverConfig};
use od_proto::image_upload::{
    EarlyNotificationBuffer, ImageUpload, ImageUploadContext, ImageUploadRequest,
    RandomAccessUploadSource, SliceRandomAccess,
};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

fuzz_target!(|data: &[u8]| {
    // 1. DirectReceiver fed arbitrary length-delimited frames.
    let cfg = DirectReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 512,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0xA5A5_5A5A),
    };
    if let Ok(mut rx) = DirectReceiver::new(cfg) {
        let mut inflater = BoundedZlibInflater::new();
        let mut reply = [0u8; 64];
        let mut cursor = data;
        let mut steps = 0usize;
        while !cursor.is_empty() && steps < 64 {
            let len = usize::from(cursor[0]).min(cursor.len() - 1);
            let frame = &cursor[1..1 + len];
            cursor = &cursor[1 + len..];
            let _ = rx.handle_frame::<_, ()>(frame, &mut inflater, &mut reply, |_, _| Ok(()));
            steps += 1;
        }
    }

    // 2. DirectTransfer reply handling.
    let mut direct = DirectTransfer::new();
    let _ = direct.handle_frame(data);

    // 3. ImageUpload Pipe->Direct fallback & EarlyNotificationBuffer with untrusted notifications.
    let raw_payload = [0xAAu8; 512];
    let mut source = RandomAccessUploadSource::new(SliceRandomAccess {
        raw: Some(&raw_payload),
        compressed: None,
    });
    let req = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 64,
        height: 64,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: Some(0x0102_0304),
        compression: CompressionPolicy::PreferCompressed,
        uncompressed_size: 512,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        },
        true,
        244,
        DirectSecurity::Plaintext,
        4,
    );
    if let Ok(mut upload) = ImageUpload::new(req, ctx) {
        let mut early = EarlyNotificationBuffer::<8, 32>::new();
        let mut cursor = data;
        let mut steps = 0usize;
        while !cursor.is_empty() && steps < 32 {
            let len = usize::from(cursor[0]).min(cursor.len() - 1);
            let frame = &cursor[1..1 + len];
            cursor = &cursor[1 + len..];
            let _ = early.push(0, frame);
            let _ = upload.on_notification(frame, &mut source);
            steps += 1;
        }
    }
});
