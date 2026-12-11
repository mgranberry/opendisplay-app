# Pinned specification inputs

These inert generator inputs reside in Git submodules pinned to the following commits. Initialize them with `git submodule update --init --recursive`.

| Local file | Upstream source | Commit | SHA-256 |
| --- | --- | --- | --- |
| `upstream/opendisplay-protocol/src/opendisplay_protocol.h` | [OpenDisplay/opendisplay-protocol](https://github.com/OpenDisplay/opendisplay-protocol/blob/3b1188064e756c92aa887f930762f9ebf1537827/src/opendisplay_protocol.h) | `3b1188064e756c92aa887f930762f9ebf1537827` | `2fa46ab6cecb702802d4823d03338cb9656defb106bee812e8bd7ce3c3c445c9` |
| `upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml` | [OpenDisplay/opendisplay.org](https://github.com/OpenDisplay/opendisplay.org/blob/d7d8b5defd35398d5bd8fc444a74d69c706d9d8c/httpdocs/firmware/toolbox/config.yaml) | `d7d8b5defd35398d5bd8fc444a74d69c706d9d8c` | `78f4315932fca9064fcd05e94f902cef239953f3f52dec24097f1e287466554c` |

The user supplied authorization to use and vendor these sources. Neither pinned repository has a top-level license file, and these two files have no license notice. Verify redistribution terms before publishing the workspace.

Run `sha256sum --check vendor/SHA256SUMS` from the workspace root. The generated `HEADER_SHA256` is the SHA-256 of the exact bytes of `upstream/opendisplay-protocol/src/opendisplay_protocol.h`, including comments and line endings. `cargo xtask sync-spec --check` verifies both hashes and compares the generated Rust and Quint constants byte for byte with the committed output. It also checks the generated TLV codecs, and CI runs it with the submodules checked out at the recorded gitlinks. It should obtain the files from the pinned commits, rather than assuming that the latest upstream branch still matches.

To update, select immutable upstream commits, review changes to the header and schema and their effect on compatibility, check out those commits in the submodules, update the gitlinks, this table and `SHA256SUMS`, regenerate the Rust and Quint output, review the generated diff and run the drift and conformance checks. A pin and its digest must change together in the same reviewed update. The SHA-256 check detects changes relative to the recorded manifest; review of the source revision is what establishes provenance.

## Generator inventory

The header has a mix of numeric literals with C suffixes, string literals, an include guard, and symbolic aliases such as `OD_IDENT_TARGET_FIRMWARE`. The generator must resolve supported numeric aliases and reject unsupported numeric constructs with a useful diagnostic. Preserve names sharing values, including the `0x73` LED and direct-refresh responses and the `0xFF` NACK and direct-write error. Command headers are big endian; payload lengths, SACK masks and config fields are little endian, with the direct-write end ETag in big endian. Check each field against the pinned header.

The YAML declares packed little-endian fields, LSB-0 bit numbering and zeroed unused bits. Its outer packet has a two-byte length, one-byte version, variable inner packets and a two-byte CRC. The CRC is CRC16-CCITT polynomial `0x1021`, initial value `0xFFFF`, calculated over length, version and packets with the two length bytes treated as zero and excluding the CRC itself. Reserved byte blocks are described as zero when written and ignored by older parsers; distinguish them from unused bits when defining validation.

The YAML contains 21 packet definitions, including security, touch, buzzer, flash, Find My, display drive and action packets beyond the eleven explicitly enumerated in the spec. OD-04 must account for every packet in the pinned schema and document unsupported constructs. Confirm packet names, variable-size and versioned fields, unknown packet handling, exact CRC byte order and the interpretation of reserved fields against upstream fixtures and firmware before declaring conformance. The companion `opendisplay_structs.h` at the same protocol commit is a reference for layout and CRC behavior, not an input pinned for generation here.
