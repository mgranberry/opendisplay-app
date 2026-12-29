//! Allocation-free transforms for OpenDisplay framebuffers and pixel streams.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod embedded_adapter;
mod framebuffer;
mod hold;
mod layout;
pub mod odl;
mod profile;
mod scanline;
mod scheme;
mod stream;
mod update;

pub use embedded_adapter::{
    AdapterPoll, AdapterTxFrame, EmbeddedUploadAdapter, EmbeddedUploadFootprint, FlashReadError,
    FlashScanlineSource,
};

pub use framebuffer::{
    Framebuffer, FramebufferDrawTarget, FramebufferError, FramebufferProfileError,
};
pub use hold::{pack_hold_code_rect, substitute_hold_pixel, HoldCodeError, BLACK_PIXEL_CODE};
pub use layout::{
    pack_plane, resolve_layout, FrameGeometry, FrameLayout, FrameLayoutError, PlanePackOptions,
};
pub use profile::{
    multipass_code_bits, unpack_pass_code, CalibrationEntry, CalibrationPalette, ColorProfile,
    ColorProfileError,
};
pub use scanline::{
    ScanlineCell, ScanlineError, ScanlinePacker, ScanlinePlan, ScanlineProfileError,
    ScanlineRequest, ScanlineShape, ScanlineSource, ScanlineWriteError,
};
pub use scheme::{ColorScheme, PaletteIndex};
pub use stream::{
    CompressedFrameStream, CompressedStreamError, CompressedStreamInitError,
    CompressedStreamProgress, NoZlibEncoder, ScanlineUploadGenerator,
};
pub use update::{
    diff_scanline_sources, pack_two_plane_partial, ClippedStripeTarget, ComposedPatchSource,
    DiffResult, DisplayRect, PartialPackError, PatchOriginSource, PatchedScanlineSource,
    RegionScope, ReplayDrawTargetSource, SceneBaseline, UpdatePlanError, UpdateSourceError,
};

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_graphics_core::{
        pixelcolor::{Gray2, IntoStorage},
        prelude::{DrawTarget, Point},
        Pixel,
    };

    #[test]
    fn mono_rows_pad_and_pack_msb_first() {
        let mut bytes = [0xff; 2];
        let mut fb = Framebuffer::new(&mut bytes, 9, 1, ColorScheme::Mono1Bpp).unwrap();
        for x in [0, 2, 8] {
            fb.set_pixel(x, 0, 1).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0xa0, 0x80]);
    }

    #[test]
    fn dual_planes_are_plane_major_and_map_bwr_bwy_differently() {
        let mut bytes = [0; 2];
        let mut bwr = Framebuffer::new(&mut bytes, 1, 1, ColorScheme::BwrDualPlane).unwrap();
        bwr.set_pixel(0, 0, 2).unwrap();
        assert_eq!(bwr.as_bytes(), &[0x80, 0x80]);
        let mut bwy = Framebuffer::new(&mut bytes, 1, 1, ColorScheme::BwyDualPlane).unwrap();
        bwy.set_pixel(0, 0, 2).unwrap();
        assert_eq!(bwy.as_bytes(), &[0, 0x80]);
    }

    #[test]
    fn packed_cells_and_spectra_codes_match_upstream_mapping() {
        let mut bwry = [0; 1];
        let mut fb = Framebuffer::new(&mut bwry, 4, 1, ColorScheme::Bwry2Bpp).unwrap();
        for (x, i) in [0, 1, 2, 3].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, i).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0x1b]);
        let mut spectra = [0; 1];
        let mut fb = Framebuffer::new(&mut spectra, 2, 1, ColorScheme::Spectra6Nibble).unwrap();
        fb.set_pixel(0, 0, 4).unwrap();
        fb.set_pixel(1, 0, 5).unwrap();
        assert_eq!(fb.as_bytes(), &[0x56]);
        assert!(matches!(
            fb.set_pixel(0, 0, 6),
            Err(FramebufferError::InvalidPaletteIndex { .. })
        ));
    }

    #[test]
    fn odd_width_cells_zero_pad_each_row() {
        let mut bwry = [0; 1];
        let mut fb = Framebuffer::new(&mut bwry, 3, 1, ColorScheme::Bwry2Bpp).unwrap();
        for (x, index) in [1, 2, 3].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0x6c]);

        let mut spectra = [0; 2];
        let mut fb = Framebuffer::new(&mut spectra, 3, 1, ColorScheme::Spectra6Nibble).unwrap();
        for (x, index) in [4, 5, 0].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0x56, 0x00]);

        let mut gray16 = [0; 2];
        let mut fb = Framebuffer::new(&mut gray16, 3, 1, ColorScheme::Gray16Bpp4).unwrap();
        for (x, index) in [10, 11, 12].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0xab, 0xc0]);

        let mut gray4 = [0; 2];
        let mut fb = Framebuffer::new(&mut gray4, 3, 1, ColorScheme::Gray4Bpp2).unwrap();
        for (x, index) in [0, 1, 2].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0xc0, 0xa0]);
    }

    #[test]
    fn gray_formats_and_invalid_storage_are_checked() {
        let mut planes = [0; 2];
        let mut gray4 = Framebuffer::new(&mut planes, 1, 1, ColorScheme::Gray4Bpp2).unwrap();
        gray4.set_pixel(0, 0, 0).unwrap();
        assert_eq!(gray4.as_bytes(), &[0x80, 0x80]);
        let mut gray16 = [0; 1];
        let mut gray = Framebuffer::new(&mut gray16, 2, 1, ColorScheme::Gray16Bpp4).unwrap();
        gray.set_pixel(0, 0, 10).unwrap();
        gray.set_pixel(1, 0, 15).unwrap();
        assert_eq!(gray.as_bytes(), &[0xaf]);
        assert!(matches!(
            Framebuffer::new(&mut [], 1, 1, ColorScheme::Mono1Bpp),
            Err(FramebufferError::BufferTooSmall { .. })
        ));
        let mut short_buffer = [0xa5; 1];
        assert!(matches!(
            Framebuffer::new(&mut short_buffer, 9, 1, ColorScheme::Mono1Bpp),
            Err(FramebufferError::BufferTooSmall {
                required: 2,
                available: 1
            })
        ));
        assert_eq!(short_buffer, [0xa5]);
        assert_eq!(
            ColorScheme::Mono1Bpp.required_len(0, 2),
            Err(FramebufferError::ZeroDimension)
        );
    }

    #[test]
    fn framebuffer_is_a_draw_target_for_palette_colors() {
        let mut bytes = [0u8; 1];
        let mut framebuffer = Framebuffer::new(&mut bytes, 2, 1, ColorScheme::Bwry2Bpp).unwrap();
        framebuffer
            .draw_target_with(|gray: Gray2| match gray.into_storage() {
                0 => 0,
                1 => 2,
                2 => 3,
                3 => 1,
                _ => unreachable!("Gray2 has only four values"),
            })
            .draw_iter([
                Pixel(Point::new(0, 0), Gray2::new(1)),
                Pixel(Point::new(1, 0), Gray2::new(2)),
                Pixel(Point::new(-1, 0), Gray2::new(3)),
            ])
            .unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0xb0]);
    }

    #[test]
    fn draw_target_mapper_can_target_a_deeper_palette() {
        let mut bytes = [0u8; 1];
        let mut framebuffer = Framebuffer::new(&mut bytes, 2, 1, ColorScheme::Gray16Bpp4).unwrap();
        framebuffer
            .draw_target_with(|gray: Gray2| gray.into_storage() * 5)
            .draw_iter([
                Pixel(Point::new(0, 0), Gray2::new(1)),
                Pixel(Point::new(1, 0), Gray2::new(2)),
            ])
            .unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0x5a]);
    }

    #[test]
    fn seven_color_profile_uses_its_wire_scheme_and_palette_size() {
        let scheme = ColorScheme::from_display_config(7).unwrap();
        assert_eq!(scheme, ColorScheme::SevenColor);
        assert_eq!(scheme.required_len(2, 1), Ok(1));
        assert_eq!(ColorScheme::from_display_config(8), None);
        assert_eq!(ColorScheme::from_display_config(10), None);

        let mut bytes = [0; 1];
        let mut framebuffer = Framebuffer::new(&mut bytes, 2, 1, scheme).unwrap();
        framebuffer.set_pixel(0, 0, 6).unwrap();
        framebuffer.set_pixel(1, 0, 1).unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0x61]);
    }

    #[test]
    fn framebuffer_layout_matches_direct_plane_packing() {
        let pixels = [1, 0, 1, 1, 0, 1, 0, 0, 1, 1, 0, 1, 1, 0, 0, 1];
        let layout = FrameLayout {
            frame_scan: 2 | 4 | 8,
            plane_invert: 1,
            ..FrameLayout::default()
        };
        let mut storage = [0; 2];
        let mut framebuffer = Framebuffer::new(&mut storage, 8, 2, ColorScheme::Mono1Bpp).unwrap();
        for (i, pixel) in pixels.iter().copied().enumerate() {
            framebuffer
                .set_pixel((i % 8) as u16, (i / 8) as u16, pixel)
                .unwrap();
        }
        let mut expected = [0; 2];
        pack_plane(
            &pixels,
            8,
            2,
            PlanePackOptions {
                bits: 1,
                layout,
                white_code: 1,
                plane: 0,
                plane_count: 1,
            },
            &mut expected,
        )
        .unwrap();
        let mut actual = [0; 2];
        assert_eq!(framebuffer.pack_layout(layout, &mut actual), Ok(2));
        assert_eq!(actual, expected);
    }

    #[test]
    fn identity_layout_preserves_every_scheme_and_plane() {
        let schemes = [
            ColorScheme::Mono1Bpp,
            ColorScheme::BwrDualPlane,
            ColorScheme::BwyDualPlane,
            ColorScheme::Bwry2Bpp,
            ColorScheme::Spectra6Nibble,
            ColorScheme::Gray4Bpp2,
            ColorScheme::Gray16Bpp4,
            ColorScheme::SevenColor,
        ];
        for scheme in schemes {
            let required = scheme.required_len(5, 3).unwrap();
            let mut storage = [0; 64];
            let mut frame = Framebuffer::new(&mut storage[..required], 5, 3, scheme).unwrap();
            let max = match scheme {
                ColorScheme::Mono1Bpp => 2,
                ColorScheme::BwrDualPlane
                | ColorScheme::BwyDualPlane
                | ColorScheme::Bwry2Bpp
                | ColorScheme::Gray4Bpp2 => 4,
                ColorScheme::Spectra6Nibble => 6,
                ColorScheme::Gray16Bpp4 => 16,
                ColorScheme::SevenColor => 7,
            };
            for y in 0..3usize {
                for x in 0..5usize {
                    frame
                        .set_pixel(x as u16, y as u16, ((x + y * 5) % max) as u8)
                        .unwrap();
                }
            }
            let mut packed = [0; 64];
            assert_eq!(
                frame.pack_layout(FrameLayout::default(), &mut packed),
                Ok(required)
            );
            let row_bytes = scheme.row_bytes(5).unwrap();
            let plane_bytes = row_bytes * 3;
            let bits = scheme.bits();
            let cells_per_byte = 8 / bits;
            for y in 0..3usize {
                for x in 0..5usize {
                    let index = ((x + y * 5) % max) as u8;
                    for plane in 0..scheme.planes() {
                        let byte = packed[plane * plane_bytes + y * row_bytes + x / cells_per_byte];
                        let shift = (cells_per_byte - 1 - x % cells_per_byte) * bits;
                        let actual = (byte >> shift) & ((1 << bits) - 1) as u8;
                        assert_eq!(
                            actual,
                            scheme::palette_plane_code(scheme, index, plane).unwrap(),
                            "scheme {scheme:?}, pixel ({x}, {y}), plane {plane}"
                        );
                    }
                }
            }
            let trailing_cells = 5 % cells_per_byte;
            if trailing_cells != 0 {
                for plane in 0..scheme.planes() {
                    let byte = packed[plane * plane_bytes + row_bytes - 1];
                    for slot in trailing_cells..cells_per_byte {
                        let shift = (cells_per_byte - 1 - slot) * bits;
                        let actual = (byte >> shift) & ((1 << bits) - 1) as u8;
                        assert_eq!(
                            actual, 0,
                            "scheme {scheme:?}, padding slot {slot}, plane {plane}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_layout_and_short_output_leave_storage_unchanged() {
        let codes = [0, 1, 2, 3];
        let invalid = FrameLayout {
            frame_split: 1,
            part_width: 1,
            part_stride: 1,
            ..FrameLayout::default()
        };
        let mut output = [0xa5; 4];
        let options = PlanePackOptions {
            bits: 2,
            layout: invalid,
            white_code: 1,
            plane: 0,
            plane_count: 1,
        };
        assert!(pack_plane(&codes, 4, 1, options, &mut output).is_err());
        assert_eq!(output, [0xa5; 4]);

        let mut short = [0x5a; 1];
        let two_rows = [0, 1, 2, 3, 0, 1, 2, 3];
        assert!(matches!(
            pack_plane(
                &two_rows,
                4,
                2,
                PlanePackOptions {
                    bits: 2,
                    layout: FrameLayout::default(),
                    white_code: 1,
                    plane: 0,
                    plane_count: 1,
                },
                &mut short
            ),
            Err(FrameLayoutError::BufferTooSmall { .. })
        ));
        assert_eq!(short, [0x5a]);

        let nibble_halves = FrameLayout {
            frame_split: 1,
            part_width: 2,
            part_stride: 2,
            pixel_pack: 1,
            ..FrameLayout::default()
        };
        let mut untouched = [0x33; 2];
        assert!(pack_plane(
            &codes,
            4,
            1,
            PlanePackOptions {
                bits: 2,
                layout: nibble_halves,
                white_code: 1,
                plane: 0,
                plane_count: 1,
            },
            &mut untouched,
        )
        .is_err());
        assert_eq!(untouched, [0x33; 2]);
    }

    #[test]
    fn pack_row_plane_pads_trailing_cells_and_matches_all_schemes() {
        let mut out = [0u8; 4];
        // Odd width 5 on Mono1Bpp with white pad index 1 -> trailing 3 bits are 1.
        let n = ColorScheme::Mono1Bpp.pack_row_plane(0, &[1, 0, 1, 0, 0], 1, &mut out);
        assert_eq!(n, 1);
        assert_eq!(out[0], 0b1010_0111);

        // Odd width 3 on Spectra6Nibble with white pad index 1 -> indices [4, 5, 0] -> panel codes [5, 6, 0], pad 1.
        let n = ColorScheme::Spectra6Nibble.pack_row_plane(0, &[4, 5, 0], 1, &mut out);
        assert_eq!(n, 2);
        assert_eq!(&out[..2], &[0x56, 0x01]);

        // Out-of-range plane returns 0 without mutating output.
        let mut guard = [0xAA; 2];
        assert_eq!(
            ColorScheme::Mono1Bpp.pack_row_plane(1, &[0, 1], 1, &mut guard),
            0
        );
        assert_eq!(guard, [0xAA; 2]);
    }

    #[test]
    fn display_rect_checked_aligned_enclosing_and_two_plane_partial() {
        assert_eq!(
            DisplayRect::checked_aligned(0, 0, 8, 2, 0, 16, 4),
            Err(UpdatePlanError::InvalidAlignment)
        );
        assert_eq!(
            DisplayRect::checked_aligned(1, 0, 8, 2, 8, 16, 4),
            Err(UpdatePlanError::UnalignedRect)
        );
        assert_eq!(
            DisplayRect::checked_aligned(0, 0, 6, 2, 8, 16, 4),
            Err(UpdatePlanError::UnalignedRect)
        );
        assert_eq!(
            DisplayRect::checked_aligned(8, 0, 16, 2, 8, 16, 4),
            Err(UpdatePlanError::OutOfBounds)
        );
        assert_eq!(
            DisplayRect::checked_aligned(0, 0, 0, 2, 8, 16, 4),
            Err(UpdatePlanError::EmptyRect)
        );

        let rects = [
            DisplayRect {
                x: 3,
                y: 1,
                w: 4,
                h: 2,
            },
            DisplayRect {
                x: 10,
                y: 2,
                w: 3,
                h: 2,
            },
        ];
        let enclosing = DisplayRect::enclosing_aligned(&rects, 8, 16, 4)
            .unwrap()
            .unwrap();
        assert_eq!(
            enclosing,
            DisplayRect {
                x: 0,
                y: 1,
                w: 16,
                h: 3,
            }
        );
        assert_eq!(enclosing.plane_bytes(ColorScheme::Mono1Bpp), Some(6));

        struct ConstSource(u8);
        impl ScanlineSource for ConstSource {
            type Error = core::convert::Infallible;
            fn render_block(
                &mut self,
                _plan: &ScanlinePlan,
                request: ScanlineRequest,
                pixels: &mut [u8],
            ) -> Result<(), Self::Error> {
                pixels[..request.pixel_count()].fill(self.0);
                Ok(())
            }
        }
        let rect = DisplayRect {
            x: 8,
            y: 0,
            w: 8,
            h: 2,
        };
        let mut scratch = [0u8; 8];
        // Short output leaves buffer untouched.
        let mut short = [0x5A; 3];
        assert!(matches!(
            pack_two_plane_partial(
                rect,
                16,
                4,
                ColorScheme::Mono1Bpp,
                FrameLayout::default(),
                &mut ConstSource(0),
                &mut ConstSource(1),
                &mut scratch,
                &mut short,
            ),
            Err(PartialPackError::BufferTooSmall {
                required: 4,
                available: 3,
            })
        ));
        assert_eq!(short, [0x5A; 3]);

        // Exact output packs old plane (0x00) then new plane (0xFF).
        let mut out = [0u8; 4];
        let written = pack_two_plane_partial(
            rect,
            16,
            4,
            ColorScheme::Mono1Bpp,
            FrameLayout::default(),
            &mut ConstSource(0),
            &mut ConstSource(1),
            &mut scratch,
            &mut out,
        )
        .unwrap();
        assert_eq!(written, 4);
        assert_eq!(out, [0x00, 0x00, 0xFF, 0xFF]);
    }
}
