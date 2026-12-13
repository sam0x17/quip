use super::*;

fn size(width: u32, height: u32) -> Option<ImageDimensions> {
    Some(ImageDimensions { width, height })
}

fn tokens(profile: ImageTokenProfile, width: u32, height: u32) -> u64 {
    profile.image_tokens(size(width, height))
}

#[test]
fn hand_computed_qwen4_counts_include_both_vision_delimiters() {
    use ImageTokenProfile::*;
    // 1920 x 1080 needs no downscale. 1080 / 32 = 33.75 rounds to 34 and
    // 1920 / 32 = 60, so the grid is 34 x 60 = 2,040 merged patches. llama.cpp
    // allows 2,166,784 pixels and 1088 x 1920 = 2,088,960 fits.
    for profile in [Qwen4Omlx, Qwen4LlamaCpp, Qwen4Conservative] {
        assert_eq!(tokens(profile, 1920, 1080), 2_042);
    }
    // A 1 x 1 image is far below 65,536 pixels: beta = 256, and each edge
    // becomes ceil(256 / 32) * 32 = 256, so 8 x 8 = 64 patches. llama.cpp
    // first aligns both edges to 32, then beta = sqrt(8192) = 90.5 gives
    // ceil(90.5 / 32) = 3 per edge, 9 patches.
    assert_eq!(tokens(Qwen4Omlx, 1, 1), 66);
    assert_eq!(tokens(Qwen4LlamaCpp, 1, 1), 11);
    // 4000 x 3000: oMLX thumbnails to 2048 x 1536 = 64 x 48 = 3,072 patches.
    // The model processor alone keeps 4000 x 3008, below its 16.7M-pixel cap,
    // for 125 x 94 = 11,750. llama.cpp scales by beta = sqrt(12e6 / 2,166,784)
    // = 2.3533 to floor(53.1) x floor(39.8) = 53 x 39 = 2,067.
    assert_eq!(tokens(Qwen4Omlx, 4000, 3000), 3_074);
    assert_eq!(tokens(Qwen4LlamaCpp, 4000, 3000), 2_069);
    assert_eq!(tokens(Qwen4Conservative, 4000, 3000), 11_752);
    // 1040 / 32 = 32.5 rounds half to even, giving 32 x 32 rather than 33 x 33.
    assert_eq!(tokens(Qwen4Omlx, 1040, 1040), 1_026);
    assert_eq!(tokens(Qwen4LlamaCpp, 1040, 1040), 1_026);
    // An extreme 1 x 4000 strip: oMLX thumbnails it to 1 x 2048. The rounded
    // area is zero, so beta = sqrt(65,536 / 2048) = 5.657 and the edges become
    // 363 x 1 patches.
    assert_eq!(tokens(Qwen4Omlx, 1, 4000), 365);
    // 4000 x 20 becomes 2048 x 10. Pillow's exact size gives 115 patches;
    // the draft-decoding allowance charges 2048 x 8, which gives 128.
    assert_eq!(tokens(Qwen4Omlx, 4000, 20), 130);
    // 2048 x 2048 is exactly 46 x 46 merged patches in llama.cpp after its
    // single-precision rescale.
    assert_eq!(tokens(Qwen4LlamaCpp, 2048, 2048), 2_118);
}

/// Merged patches computed independently by the transformers `smart_resize`
/// and Pillow `thumbnail` code run in Python, and by llama.cpp's
/// `calc_size_preserved_ratio` compiled from C++. Columns: width, height,
/// oMLX, model processor without downscaling, llama.cpp.
const ORACLE: [(u32, u32, u64, u64, u64); 35] = [
    (1, 1, 64, 64, 9),
    (16, 16, 64, 64, 9),
    (31, 17, 66, 66, 12),
    (32, 32, 64, 64, 9),
    (48, 48, 64, 64, 9),
    (100, 50, 72, 72, 8),
    (256, 256, 64, 64, 64),
    (255, 257, 64, 64, 64),
    (800, 600, 475, 475, 475),
    (1040, 1040, 1024, 1024, 1024),
    (1280, 720, 880, 880, 880),
    (1366, 768, 1032, 1032, 1032),
    (1440, 900, 1260, 1260, 1260),
    (1920, 1080, 2040, 2040, 2040),
    (2560, 1440, 2304, 3600, 2074),
    (2880, 1800, 2560, 5040, 2088),
    (3024, 1964, 2688, 5734, 2109),
    (3456, 2234, 2624, 7560, 2052),
    (3840, 2160, 2304, 8160, 2074),
    (5120, 2880, 2304, 14400, 2074),
    (4000, 3000, 3072, 11750, 2067),
    (4032, 3024, 3072, 11844, 2067),
    (6000, 4000, 2752, 16224, 2072),
    (8192, 8192, 4096, 16384, 2116),
    (2048, 2048, 4096, 4096, 2116),
    (2049, 2049, 4096, 4096, 2116),
    (2048, 1536, 3072, 3072, 2067),
    (2047, 1, 362, 362, 64),
    (3000, 15, 128, 114, 94),
    (4000, 20, 128, 125, 125),
    (20, 4000, 128, 125, 125),
    (1, 4000, 363, 506, 125),
    (1920, 10, 111, 111, 60),
    (10000, 50, 128, 624, 624),
    (8193, 101, 64, 768, 768),
];

#[test]
fn backend_formulas_match_independent_reference_implementations() {
    for (width, height, omlx, processor, llama) in ORACLE {
        let (w, h) = (u64::from(width), u64::from(height));
        assert_eq!(omlx_patches(w, h), omlx, "oMLX {width}x{height}");
        assert_eq!(
            processor_patches(w, h),
            processor,
            "processor {width}x{height}"
        );
        assert_eq!(llama_cpp_patches(w, h), llama, "llama.cpp {width}x{height}");
        assert_eq!(
            tokens(ImageTokenProfile::Qwen4Conservative, width, height),
            omlx.max(processor).max(llama) + VISION_DELIMITER_TOKENS
        );
        // Every estimate is symmetric, so EXIF rotation cannot change it.
        for profile in [
            ImageTokenProfile::Qwen4Omlx,
            ImageTokenProfile::Qwen4LlamaCpp,
            ImageTokenProfile::Qwen4Conservative,
        ] {
            assert_eq!(
                tokens(profile, width, height),
                tokens(profile, height, width)
            );
        }
    }
}

#[test]
fn pillow_thumbnail_sizes_follow_its_aspect_rounding() {
    assert_eq!(pillow_thumbnail(4000, 3000, 2048), (2048, 1536));
    assert_eq!(pillow_thumbnail(3000, 4000, 2048), (1536, 2048));
    assert_eq!(pillow_thumbnail(4000, 20, 2048), (2048, 10));
    assert_eq!(pillow_thumbnail(1, 4000, 2048), (1, 2048));
    assert_eq!(pillow_thumbnail(8193, 101, 2048), (2048, 25));
    assert_eq!(pillow_thumbnail(2048, 100, 2048), (2048, 100));
}

#[test]
fn unreadable_images_use_each_backends_per_image_maximum() {
    assert_eq!(ImageTokenProfile::Qwen4Omlx.unknown_image_tokens(), 4_098);
    assert_eq!(
        ImageTokenProfile::Qwen4LlamaCpp.unknown_image_tokens(),
        2_118
    );
    assert_eq!(
        ImageTokenProfile::Qwen4Conservative.unknown_image_tokens(),
        16_386
    );
    assert_eq!(
        ImageTokenProfile::default(),
        ImageTokenProfile::Qwen4Conservative
    );
    // A sweep of sizes up to 200:1 never exceeds the unknown-size charge.
    let sides = [
        1_u32, 7, 15, 16, 31, 33, 100, 255, 1000, 1039, 1041, 2047, 2048, 2049, 3000, 4095, 4097,
        8191, 10_000, 30_000, 65_535,
    ];
    for &width in &sides {
        for &height in &sides {
            if width.max(height) > 200 * width.min(height) {
                continue;
            }
            for profile in [
                ImageTokenProfile::Qwen4Omlx,
                ImageTokenProfile::Qwen4LlamaCpp,
                ImageTokenProfile::Qwen4Conservative,
            ] {
                assert!(
                    tokens(profile, width, height) <= profile.unknown_image_tokens(),
                    "{profile:?} {width}x{height}"
                );
            }
        }
    }
}

/// The claude-api skill's `resized_size`, run in Python 3 with its own
/// examples and a few more, gives these sizes.
#[test]
fn claude_resizes_to_the_largest_fit_of_both_limits() {
    let standard = |w, h| resized_size(w, h, ANTHROPIC_STANDARD_EDGE, ANTHROPIC_STANDARD_TOKENS);
    let high = |w, h| resized_size(w, h, ANTHROPIC_HIGH_RES_EDGE, ANTHROPIC_HIGH_RES_TOKENS);
    // The skill's two examples: the token limit decides, not the edge.
    assert_eq!(standard(1920, 1080), (1456, 819));
    assert_eq!(standard(1075, 1520), (924, 1307));
    // Within both limits: unchanged.
    assert_eq!(standard(800, 600), (800, 600));
    assert_eq!(high(1920, 1080), (1920, 1080));
    assert_eq!(standard(1, 1), (1, 1));
    // An extreme aspect keeps at least one pixel on the short side.
    assert_eq!(standard(100_000, 1), (1568, 1));
    assert_eq!(standard(1, 100_000), (1, 1568));
    assert_eq!(high(100_000, 1), (2576, 1));
    // Large photos.
    assert_eq!(standard(4_000, 3_000), (1270, 952));
    assert_eq!(high(4_000, 3_000), (2212, 1659));
    assert_eq!(standard(10_000, 10_000), (1092, 1092));
    assert_eq!(high(10_000, 10_000), (1932, 1932));
    assert_eq!(standard(7_000, 2_100), (1568, 470));
    assert_eq!(high(7_000, 2_100), (2576, 773));
}

#[test]
fn claude_tokens_tile_the_resized_image_without_delimiters() {
    use ImageTokenProfile::*;
    // 1920 x 1080 on the standard tier fits as 1456 x 819: 52 x 30 tiles.
    assert_eq!(tokens(AnthropicStandard, 1920, 1080), 52 * 30);
    // The high-res tier takes it whole: ceil(1920 / 28) = 69, ceil(1080 / 28)
    // = 39.
    assert_eq!(tokens(AnthropicHighRes, 1920, 1080), 69 * 39);
    // 1075 x 1520 becomes 924 x 1307: 33 x 47 tiles.
    assert_eq!(tokens(AnthropicStandard, 1075, 1520), 33 * 47);
    // Small images cost one token per started tile.
    assert_eq!(tokens(AnthropicHighRes, 1, 1), 1);
    assert_eq!(tokens(AnthropicStandard, 29, 28), 2);
    // Unknown dimensions charge the tier's limit.
    assert_eq!(AnthropicHighRes.unknown_image_tokens(), 4_784);
    assert_eq!(AnthropicStandard.unknown_image_tokens(), 1_568);
    // The Python port's counts for large images, each within its tier.
    for (width, height, standard, high) in [
        (4_000, 3_000, 1_564, 4_740),
        (10_000, 10_000, 1_521, 4_761),
        (3_000, 50, 56, 184),
        (7_000, 2_100, 952, 2_576),
    ] {
        assert_eq!(
            tokens(AnthropicStandard, width, height),
            standard,
            "{width}x{height}"
        );
        assert_eq!(
            tokens(AnthropicHighRes, width, height),
            high,
            "{width}x{height}"
        );
    }
}

#[test]
fn external_tiers_choose_their_profiles() {
    use quip_types::ImageTier;
    assert_eq!(
        ImageTokenProfile::for_image_tier(ImageTier::AnthropicHighRes),
        Some(ImageTokenProfile::AnthropicHighRes)
    );
    assert_eq!(
        ImageTokenProfile::for_image_tier(ImageTier::AnthropicStandard),
        Some(ImageTokenProfile::AnthropicStandard)
    );
    assert_eq!(
        ImageTokenProfile::for_image_tier(ImageTier::OpenAi),
        Some(ImageTokenProfile::OpenAiResponses)
    );
    use quip_external_config::claude::models::ImageTier as Claude;
    assert_eq!(
        claude_image_tier(Claude::HighRes),
        ImageTier::AnthropicHighRes
    );
    assert_eq!(
        claude_image_tier(Claude::Standard),
        ImageTier::AnthropicStandard
    );
    assert_eq!(
        serde_json::to_value([
            ImageTier::AnthropicHighRes,
            ImageTier::AnthropicStandard,
            ImageTier::OpenAi
        ])
        .unwrap(),
        serde_json::json!(["anthropic_high_res", "anthropic_standard", "openai"])
    );
}

#[test]
fn openai_images_are_charged_per_patch_after_the_high_detail_fit() {
    let profile = ImageTokenProfile::OpenAiResponses;
    let tokens = |width, height| profile.image_tokens(Some(ImageDimensions { width, height }));
    // Within both limits: one token per started 32 x 32 patch.
    assert_eq!(tokens(32, 32), 1);
    assert_eq!(tokens(33, 32), 2);
    assert_eq!(tokens(1_024, 1_024), 1_024);
    assert_eq!(tokens(1, 1), 1);
    // 1600 x 1600 is 2,500 patches exactly.
    assert_eq!(openai_size(1_600, 1_600), (1_600, 1_600));
    assert_eq!(tokens(1_600, 1_600), 2_500);
    // Over the patch budget: scaled by area, the grid rounded down.
    assert_eq!(openai_size(2_048, 2_048), (1_600, 1_600));
    let (width, height) = openai_size(2_048, 1_536);
    assert!((1_820..=1_824).contains(&width) && (1_364..=1_368).contains(&height));
    assert!(tokens(2_048, 1_536) <= OPENAI_MAX_PATCHES);
    assert_eq!(tokens(1_920, 1_080), 60 * 34);
    // Over the edge first: fit 2048 px, then the budget.
    assert_eq!(openai_size(8_000, 1_000), (2_048, 256));
    assert_eq!(tokens(8_000, 1_000), 512);
    assert_eq!(tokens(6_000, 6_000), 2_500);
    assert_eq!(openai_size(4_096, 32), (2_048, 16));
    assert_eq!(tokens(4_096, 32), 64);
    assert_eq!(profile.unknown_image_tokens(), OPENAI_MAX_PATCHES);
    assert_eq!(tokens(0, 0), 1);
}

/// Codex 0.175's original detail fits 6000 px and 10,000 patches, the
/// cases of its own `image_tests.rs` among them.
#[test]
fn openai_images_at_original_detail_fit_the_larger_limits() {
    let profile = ImageTokenProfile::OpenAiOriginal;
    let tokens = |width, height| profile.image_tokens(Some(ImageDimensions { width, height }));
    let fit = |width, height| openai_size_within(width, height, OPENAI_ORIGINAL_DETAIL);
    // Within high detail's limits and original detail's alike.
    assert_eq!(fit(1_600, 1_600), (1_600, 1_600));
    assert_eq!(fit(2_048, 2_048), (2_048, 2_048));
    assert_eq!(tokens(2_048, 2_048), 4_096);
    // 3200 x 3200 is 10,000 patches exactly.
    assert_eq!(fit(3_200, 3_200), (3_200, 3_200));
    assert_eq!(fit(4_000, 4_000), (3_200, 3_200));
    // Codex's case: over the edge, then within the budget.
    assert_eq!(fit(6_401, 100), (6_000, 94));
    assert_eq!(fit(3_000, 40), (3_000, 40));
    assert_eq!(openai_size(3_000, 40), (2_048, 27));
    assert_eq!(profile.unknown_image_tokens(), 10_000);
    assert_eq!(
        openai_size_within(2_048, 1_536, OPENAI_HIGH_DETAIL),
        openai_size(2_048, 1_536)
    );
}
