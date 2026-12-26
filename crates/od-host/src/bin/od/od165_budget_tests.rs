use super::effective_cli_payload;
use od_proto::budget::ProtectionOverhead;

#[test]
fn od165_cli_effective_payload_never_clamps_up_to_twenty() {
    // SEC2 H2D record sealing adds 4 B counter + 12 B tag = 16 B on top of `[cmd_hi, cmd_lo, ...]`.
    let h2d_expansion = 16usize;
    // 20 B wire - 16 B SEC2 expansion = 4 B (NOT 20 B).
    assert_eq!(
        effective_cli_payload(20, ProtectionOverhead::Sec2H2d),
        Ok(20 - h2d_expansion)
    );
    // 100 B wire - 16 B SEC2 expansion = 84 B exact unsealed command frame.
    assert_eq!(
        effective_cli_payload(100, ProtectionOverhead::Sec2H2d),
        Ok(84)
    );
    // Exact 4 B minimum viable route payload (`MIN_VIABLE_ROUTE_PAYLOAD`) passes; 1 B short (19 B) rejects.
    assert_eq!(
        effective_cli_payload(h2d_expansion + 4, ProtectionOverhead::Sec2H2d),
        Ok(4)
    );
    assert!(effective_cli_payload(h2d_expansion + 3, ProtectionOverhead::Sec2H2d).is_err());
    assert!(effective_cli_payload(h2d_expansion + 2, ProtectionOverhead::Sec2H2d).is_err());
    assert!(effective_cli_payload(h2d_expansion, ProtectionOverhead::Sec2H2d).is_err());
    // Standard BLE 244 B and larger LAN 1024 B frames across Plain, V1 (+31), and Sec2 (+16).
    assert_eq!(
        effective_cli_payload(244, ProtectionOverhead::Plain),
        Ok(244)
    );
    assert_eq!(
        effective_cli_payload(244, ProtectionOverhead::Sec2H2d),
        Ok(244 - h2d_expansion)
    );
    assert_eq!(
        effective_cli_payload(244, ProtectionOverhead::Custom(31)),
        Ok(244 - 31)
    );
    assert_eq!(
        effective_cli_payload(1024, ProtectionOverhead::Plain),
        Ok(1024)
    );
    assert_eq!(
        effective_cli_payload(1024, ProtectionOverhead::Sec2H2d),
        Ok(1024 - h2d_expansion)
    );
    // MTU reduction across attempts reflects the smaller route ceiling immediately.
    assert_eq!(
        effective_cli_payload(185 - 3, ProtectionOverhead::Sec2H2d),
        Ok(182 - h2d_expansion)
    );
}
