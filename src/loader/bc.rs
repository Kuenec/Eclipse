use super::bc7;
use super::etc2::Texel;

pub(super) type Rgb = [i32; 3];

const CHANNEL_LEVELS: Rgb = [31, 63, 31];
const COVARIANCE_LIMIT: i32 = 1 << 15;
const AXIS_LIMIT: i32 = 1 << 10;
const AXIS_ITERATIONS: usize = 4;
const REFITS: usize = 2;
const ENDPOINT_THIRDS: [[i32; 2]; 4] = [[3, 0], [0, 3], [2, 1], [1, 2]];
const SWAPPED_ENDPOINTS: u32 = 0x5555_5555;

fn expand_channel(channel: usize, level: i32) -> i32 {
    match channel {
        1 => (level << 2) | (level >> 4),
        _ => (level << 3) | (level >> 2),
    }
}

fn quantize(color: Rgb) -> Rgb {
    std::array::from_fn(|c| (color[c] * CHANNEL_LEVELS[c] + 127) / 255)
}

fn level_below(channel: usize, value: i32) -> i32 {
    let level = value * CHANNEL_LEVELS[channel] / 255;
    if level < CHANNEL_LEVELS[channel] && expand_channel(channel, level + 1) <= value {
        level + 1
    } else {
        level
    }
}

fn level_above(channel: usize, value: i32) -> i32 {
    let level = level_below(channel, value);
    if expand_channel(channel, level) < value {
        level + 1
    } else {
        level
    }
}

fn widened(ends: [Rgb; 2]) -> [Rgb; 2] {
    let mut endpoints = [[0; 3]; 2];
    for c in 0..3 {
        let (first, second) = (ends[0][c], ends[1][c]);
        (endpoints[0][c], endpoints[1][c]) = if first >= second {
            (level_above(c, first), level_below(c, second))
        } else {
            (level_below(c, first), level_above(c, second))
        };
    }
    endpoints
}

fn palette(endpoints: [Rgb; 2]) -> [Rgb; 4] {
    let [first, second] =
        endpoints.map(|levels| std::array::from_fn(|c| expand_channel(c, levels[c])));
    let third = |near: Rgb, far: Rgb| std::array::from_fn(|c| (2 * near[c] + far[c] + 1) / 3);
    [first, second, third(first, second), third(second, first)]
}

#[derive(Clone, Copy)]
struct Selection {
    indices: u32,
    error: i32,
}

fn select(texels: &[Rgb; 16], palette: &[Rgb; 4]) -> Selection {
    let mut selection = Selection {
        indices: 0,
        error: 0,
    };
    for (i, texel) in texels.iter().enumerate() {
        let distance = |color: &Rgb| -> i32 { (0..3).map(|c| (texel[c] - color[c]).pow(2)).sum() };
        let (index, error) = (0u32..)
            .zip(palette.iter().map(distance))
            .min_by_key(|&(_, error)| error)
            .expect("four palette colors");
        selection.indices |= index << (2 * i);
        selection.error += error;
    }
    selection
}

fn shrink_below(limit: i32, mut vector: Rgb) -> Rgb {
    let mut largest = vector.map(i32::abs).into_iter().fold(0, i32::max);
    while largest >= limit {
        vector = vector.map(|v| v >> 1);
        largest >>= 1;
    }
    vector
}

pub(super) fn principal_axis(centered: &[Rgb; 16]) -> Rgb {
    let mut covariance = [[0i32; 3]; 3];
    for texel in centered {
        for (row, a) in covariance.iter_mut().zip(texel) {
            for (entry, b) in row.iter_mut().zip(texel) {
                *entry += a * b;
            }
        }
    }
    let variance: Rgb = std::array::from_fn(|c| covariance[c][c]);
    let mut shift = 0;
    while (variance.into_iter().fold(0, i32::max) >> shift) >= COVARIANCE_LIMIT {
        shift += 1;
    }
    let covariance = covariance.map(|row| row.map(|entry| entry >> shift));
    let widest = (0..3).rev().max_by_key(|&c| variance[c]).expect("channels");
    let mut axis = shrink_below(AXIS_LIMIT, covariance[widest]);
    for _ in 0..AXIS_ITERATIONS {
        axis = shrink_below(
            AXIS_LIMIT,
            covariance.map(|row| (0..3).map(|c| row[c] * axis[c]).sum()),
        );
    }
    axis
}

fn mean_endpoints(sum: Rgb) -> [Rgb; 2] {
    let mut endpoints = [[0; 3]; 2];
    for c in 0..3 {
        let below = level_below(c, sum[c] / 16);
        let above = (below + 1).min(CHANNEL_LEVELS[c]);
        let (first, second) = [
            (below, below),
            (below, above),
            (above, below),
            (above, above),
        ]
        .into_iter()
        .min_by_key(|&(first, second)| {
            let blend = (2 * expand_channel(c, first) + expand_channel(c, second) + 1) / 3;
            (16 * blend - sum[c]).abs()
        })
        .expect("four endpoint pairs");
        endpoints[0][c] = first;
        endpoints[1][c] = second;
    }
    endpoints
}

pub(super) fn least_squares_endpoints(
    texels: impl Iterator<Item = (Rgb, [i32; 2])>,
) -> Option<[Rgb; 2]> {
    let (mut first_weight, mut second_weight, mut shared_weight) = (0, 0, 0);
    let (mut first, mut second) = ([0; 3], [0; 3]);
    for (texel, [a, b]) in texels {
        first_weight += a * a;
        second_weight += b * b;
        shared_weight += a * b;
        for c in 0..3 {
            first[c] += a * texel[c];
            second[c] += b * texel[c];
        }
    }
    let determinant = first_weight * second_weight - shared_weight * shared_weight;
    if determinant == 0 {
        return None;
    }
    let solve = |own: Rgb, other: Rgb, other_weight: i32| -> Rgb {
        std::array::from_fn(|c| {
            let scaled = 3 * (own[c] * other_weight - other[c] * shared_weight);
            ((scaled.max(0) + determinant / 2) / determinant).min(255)
        })
    };
    Some([
        solve(first, second, second_weight),
        solve(second, first, first_weight),
    ])
}

fn refit(texels: &[Rgb; 16], indices: u32) -> Option<[Rgb; 2]> {
    least_squares_endpoints(
        texels
            .iter()
            .enumerate()
            .map(|(i, &texel)| (texel, ENDPOINT_THIRDS[(indices >> (2 * i) & 3) as usize])),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BcFormat {
    Bc1,
    Bc3,
    Bc7,
}

impl BcFormat {
    pub(crate) const fn block_bytes(self) -> usize {
        match self {
            Self::Bc1 => 8,
            Self::Bc3 | Self::Bc7 => 16,
        }
    }

    pub(crate) fn encode(self, texels: &[Texel; 16], block: &mut [u8]) {
        match self {
            Self::Bc1 => block.copy_from_slice(&color_block(texels)),
            Self::Bc3 => {
                let (alpha, color) = block.split_at_mut(8);
                alpha.copy_from_slice(&alpha_block(texels));
                color.copy_from_slice(&color_block(texels));
            }
            Self::Bc7 => block.copy_from_slice(&bc7::opaque_block(texels)),
        }
    }
}

fn color_block(texels: &[Texel; 16]) -> [u8; 8] {
    let texels: [Rgb; 16] = texels.map(|[r, g, b, _]| [r, g, b].map(i32::from));
    let sum: Rgb = std::array::from_fn(|c| texels.iter().map(|texel| texel[c]).sum());
    let centered = texels.map(|texel| std::array::from_fn(|c| 16 * texel[c] - sum[c]));
    let axis = principal_axis(&centered);
    let along = centered.map(|texel| (0..3).map(|c| axis[c] * texel[c]).sum::<i32>());
    let (mut lowest, mut highest) = (0, 0);
    for i in 1..16 {
        if along[i] < along[lowest] {
            lowest = i;
        }
        if along[i] > along[highest] {
            highest = i;
        }
    }
    let ends = [texels[highest], texels[lowest]];
    let mut endpoints = ends.map(quantize);
    if endpoints[0] == endpoints[1] {
        endpoints = mean_endpoints(sum);
    }
    let mut selection = select(&texels, &palette(endpoints));
    let wide = widened(ends);
    let wide_selection = select(&texels, &palette(wide));
    if wide_selection.error < selection.error {
        endpoints = wide;
        selection = wide_selection;
    }
    for _ in 0..REFITS {
        let Some(refitted) = refit(&texels, selection.indices) else {
            break;
        };
        let refitted = refitted.map(quantize);
        let reselected = select(&texels, &palette(refitted));
        if reselected.error >= selection.error {
            break;
        }
        endpoints = refitted;
        selection = reselected;
    }
    let [mut first, mut second] = endpoints.map(|[r, g, b]| ((r << 11) | (g << 5) | b) as u16);
    let mut indices = selection.indices;
    if first < second {
        std::mem::swap(&mut first, &mut second);
        indices ^= SWAPPED_ENDPOINTS;
    }
    let mut block = [0; 8];
    block[..2].copy_from_slice(&first.to_le_bytes());
    block[2..4].copy_from_slice(&second.to_le_bytes());
    block[4..].copy_from_slice(&indices.to_le_bytes());
    block
}

fn alpha_block(texels: &[Texel; 16]) -> [u8; 8] {
    let alphas = texels.map(|texel| u64::from(texel[3]));
    let highest = alphas.into_iter().fold(0, u64::max);
    let lowest = alphas.into_iter().fold(255, u64::min);
    let range = highest - lowest;
    let mut indices = 0u64;
    for (i, alpha) in alphas.into_iter().enumerate() {
        let step = match range {
            0 => 7,
            _ => ((alpha - lowest) * 7 + range / 2) / range,
        };
        let index = match step {
            7 => 0,
            0 => 1,
            _ => 8 - step,
        };
        indices |= index << (3 * i);
    }
    (highest | (lowest << 8) | (indices << 16)).to_le_bytes()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::etc2::tests::noise;
    use super::*;

    type Block = [Texel; 16];

    pub(crate) fn stored_texels(format: BcFormat, block: &[u8]) -> Block {
        let half = |at: usize| -> [u8; 8] { block[at..at + 8].try_into().expect("eight bytes") };
        let (colors, alphas) = match format {
            BcFormat::Bc1 => (stored_colors(&half(0)), [255; 16]),
            BcFormat::Bc3 => (stored_colors(&half(8)), stored_alphas(&half(0))),
            BcFormat::Bc7 => {
                let block = block.try_into().expect("sixteen bytes");
                (bc7::tests::stored_colors(block), [255; 16])
            }
        };
        std::array::from_fn(|i| {
            let [r, g, b] = colors[i].map(|value| value as u8);
            [r, g, b, alphas[i] as u8]
        })
    }

    fn stored_colors(block: &[u8; 8]) -> [Rgb; 16] {
        let endpoint = |at: usize| {
            let packed = i32::from(u16::from_le_bytes([block[at], block[at + 1]]));
            [packed >> 11, (packed >> 5) & 63, packed & 31]
        };
        let colors = palette([endpoint(0), endpoint(2)]);
        let indices = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
        std::array::from_fn(|i| colors[(indices >> (2 * i) & 3) as usize])
    }

    fn stored_alphas(block: &[u8; 8]) -> [i32; 16] {
        let (first, second) = (i32::from(block[0]), i32::from(block[1]));
        let indices = u64::from_le_bytes(*block) >> 16;
        std::array::from_fn(|i| match (indices >> (3 * i)) & 7 {
            0 => first,
            1 => second,
            index => {
                let toward_second = index as i32 - 1;
                ((7 - toward_second) * first + toward_second * second + 3) / 7
            }
        })
    }

    fn worst_color_error(texels: &Block) -> i32 {
        let stored = stored_colors(&color_block(texels));
        texels
            .iter()
            .zip(stored)
            .flat_map(|(texel, stored)| {
                (0..3).map(move |c| (i32::from(texel[c]) - stored[c]).abs())
            })
            .fold(0, i32::max)
    }

    fn squared_color_error(texels: &Block, stored: &[Rgb; 16]) -> i32 {
        texels
            .iter()
            .zip(stored)
            .flat_map(|(texel, stored)| {
                (0..3).map(move |c| (i32::from(texel[c]) - stored[c]).pow(2))
            })
            .sum()
    }

    fn noise_blocks(count: usize) -> Vec<Block> {
        noise(count * 64)
            .as_chunks::<4>()
            .0
            .as_chunks::<16>()
            .0
            .to_vec()
    }

    #[test]
    fn a_block_of_one_color_is_stored_within_two_levels_of_it() {
        for level in 0..=255u8 {
            for color in [
                [level, level, level],
                [level, 255 - level, level / 2],
                [255 - level, 7, level],
            ] {
                let [r, g, b] = color;
                let block = [[r, g, b, 255]; 16];
                assert!(worst_color_error(&block) <= 2, "{color:?}");
            }
        }
    }

    #[test]
    fn two_colors_five_bits_can_hold_are_stored_exactly() {
        let mut block = [[255, 0, 0, 255]; 16];
        for texel in block.iter_mut().skip(5).step_by(3) {
            *texel = [0, 0, 255, 255];
        }
        assert_eq!(worst_color_error(&block), 0);
    }

    #[test]
    fn a_ramp_of_four_evenly_spaced_colors_is_stored_exactly() {
        let block: Block = std::array::from_fn(|i| {
            let level = [0, 85, 170, 255][i % 4];
            [level, level, level, 255]
        });
        assert_eq!(worst_color_error(&block), 0);
    }

    #[test]
    fn a_shallow_gradient_keeps_more_than_one_color() {
        let block: Block = std::array::from_fn(|i| {
            let level = 120 + (i % 4) as u8 * 2;
            [level, level, level, 255]
        });
        let stored = stored_colors(&color_block(&block));
        assert_ne!(stored[0], stored[3]);
        assert!(worst_color_error(&block) <= 2);
    }

    #[test]
    fn noise_is_stored_closer_than_its_mean_color_would_be() {
        for block in noise_blocks(512) {
            let mean: Rgb = std::array::from_fn(|c| {
                block.iter().map(|texel| i32::from(texel[c])).sum::<i32>() / 16
            });
            let stored = stored_colors(&color_block(&block));
            assert!(
                squared_color_error(&block, &stored) < squared_color_error(&block, &[mean; 16]),
                "{block:?}"
            );
        }
    }

    #[test]
    fn the_first_endpoint_never_sorts_below_the_second() {
        let solid = [[90, 200, 31, 255]; 16];
        for block in noise_blocks(512).into_iter().chain([solid]) {
            let stored = color_block(&block);
            let first = u16::from_le_bytes([stored[0], stored[1]]);
            let second = u16::from_le_bytes([stored[2], stored[3]]);
            assert!(first >= second, "{block:?}");
            if first == second {
                assert_eq!(stored[4..], [0; 4], "{block:?}");
            }
        }
    }

    #[test]
    fn one_alpha_fills_both_endpoints_and_selects_the_first() {
        let block = [[1, 2, 3, 0x40]; 16];
        assert_eq!(alpha_block(&block), [0x40, 0x40, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn alphas_are_stored_within_half_a_step_of_their_range() {
        for mut block in noise_blocks(512) {
            for (i, texel) in block.iter_mut().enumerate() {
                if i % 5 == 0 {
                    texel[3] = 255;
                }
            }
            let stored = alpha_block(&block);
            let (highest, lowest) = (i32::from(stored[0]), i32::from(stored[1]));
            assert!(highest >= lowest);
            for (texel, stored) in block.iter().zip(stored_alphas(&stored)) {
                let error = (i32::from(texel[3]) - stored).abs();
                assert!(error <= (highest - lowest) / 14 + 1, "{block:?}");
            }
        }
    }
}
