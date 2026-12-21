use super::bc::{least_squares_endpoints, principal_axis, Rgb};
use super::etc2::Texel;

const MODE: u32 = 1 << 3;
const MODE_BITS: u32 = 4;
const PARTITION_BITS: u32 = 6;
const LEVEL_BITS: u32 = 7;
const HIGHEST_LEVEL: i32 = 127;
const HIGHEST_INDEX: u32 = 3;
const INDEX_WEIGHTS: [i32; 4] = [0, 21, 43, 64];
const REFITS: usize = 2;
const ANCHORS: [usize; 2] = [0, 15];

#[derive(Clone, Copy)]
struct Partition {
    number: u32,
    first_subset: u16,
}

const LEFT_AND_RIGHT: Partition = Partition {
    number: 0,
    first_subset: 0x3333,
};
const TOP_AND_BOTTOM: Partition = Partition {
    number: 13,
    first_subset: 0x00FF,
};

#[derive(Clone, Copy)]
struct Endpoint {
    levels: Rgb,
    parity: i32,
}

impl Endpoint {
    fn with_parity(color: Rgb, parity: i32) -> Self {
        Self {
            levels: color.map(|value| ((value - parity + 1) >> 1).min(HIGHEST_LEVEL)),
            parity,
        }
    }

    fn nearest(color: Rgb) -> Self {
        let distance = |endpoint: Self| -> i32 {
            let stored = endpoint.color();
            (0..3).map(|c| (stored[c] - color[c]).pow(2)).sum()
        };
        let even = Self::with_parity(color, 0);
        let odd = Self::with_parity(color, 1);
        if distance(odd) < distance(even) {
            odd
        } else {
            even
        }
    }

    fn color(self) -> Rgb {
        self.levels.map(|level| 2 * level + self.parity)
    }
}

#[derive(Clone, Copy)]
struct Fit {
    endpoints: [Endpoint; 2],
    indices: [u32; 16],
    error: i32,
}

fn members(subset: u16) -> impl Iterator<Item = usize> {
    (0..16).filter(move |i| subset >> i & 1 == 1)
}

fn select(texels: &[Rgb; 16], subset: u16, endpoints: [Endpoint; 2]) -> Fit {
    let [first, second] = endpoints.map(Endpoint::color);
    let palette = INDEX_WEIGHTS.map(|weight| -> Rgb {
        std::array::from_fn(|c| ((64 - weight) * first[c] + weight * second[c] + 32) >> 6)
    });
    let mut fit = Fit {
        endpoints,
        indices: [0; 16],
        error: 0,
    };
    for i in members(subset) {
        let distance =
            |color: &Rgb| -> i32 { (0..3).map(|c| (texels[i][c] - color[c]).pow(2)).sum() };
        let (index, error) = (0u32..)
            .zip(palette.iter().map(distance))
            .min_by_key(|&(_, error)| error)
            .expect("four palette colors");
        fit.indices[i] = index;
        fit.error += error;
    }
    fit
}

fn fit(texels: &[Rgb; 16], subset: u16) -> Fit {
    let count = subset.count_ones() as i32;
    let sum: Rgb = std::array::from_fn(|c| members(subset).map(|i| texels[i][c]).sum());
    let mut centered = [[0; 3]; 16];
    for i in members(subset) {
        centered[i] = std::array::from_fn(|c| count * texels[i][c] - sum[c]);
    }
    let axis = principal_axis(&centered);
    let along = centered.map(|texel| (0..3).map(|c| axis[c] * texel[c]).sum::<i32>());
    let first_member = subset.trailing_zeros() as usize;
    let (mut lowest, mut highest) = (first_member, first_member);
    for i in members(subset) {
        if along[i] < along[lowest] {
            lowest = i;
        }
        if along[i] > along[highest] {
            highest = i;
        }
    }
    let ends = [texels[lowest], texels[highest]];
    let mut best = select(texels, subset, ends.map(Endpoint::nearest));
    for _ in 0..REFITS {
        let thirds = members(subset).map(|i| {
            let toward_second = best.indices[i] as i32;
            (texels[i], [3 - toward_second, toward_second])
        });
        let Some(ends) = least_squares_endpoints(thirds) else {
            break;
        };
        let refitted = select(texels, subset, ends.map(Endpoint::nearest));
        if refitted.error >= best.error {
            break;
        }
        best = refitted;
    }
    best
}

fn anchored(mut fit: Fit, subset: u16, anchor: usize) -> Fit {
    if fit.indices[anchor] > HIGHEST_INDEX / 2 {
        fit.endpoints.swap(0, 1);
        for i in members(subset) {
            fit.indices[i] = HIGHEST_INDEX - fit.indices[i];
        }
    }
    fit
}

struct BlockBits {
    bits: u128,
    used: u32,
}

impl BlockBits {
    fn put(&mut self, value: u32, count: u32) {
        self.bits |= u128::from(value) << self.used;
        self.used += count;
    }
}

fn packed(partition: Partition, fits: [Fit; 2]) -> [u8; 16] {
    let subsets = [partition.first_subset, !partition.first_subset];
    let fits = [
        anchored(fits[0], subsets[0], ANCHORS[0]),
        anchored(fits[1], subsets[1], ANCHORS[1]),
    ];
    let mut block = BlockBits { bits: 0, used: 0 };
    block.put(MODE, MODE_BITS);
    block.put(partition.number, PARTITION_BITS);
    for c in 0..3 {
        for fit in &fits {
            for endpoint in fit.endpoints {
                block.put(endpoint.levels[c] as u32, LEVEL_BITS);
            }
        }
    }
    for fit in &fits {
        for endpoint in fit.endpoints {
            block.put(endpoint.parity as u32, 1);
        }
    }
    for i in 0..16 {
        let fit = &fits[usize::from(subsets[1] >> i & 1)];
        block.put(fit.indices[i], if ANCHORS.contains(&i) { 1 } else { 2 });
    }
    block.bits.to_le_bytes()
}

pub(super) fn opaque_block(texels: &[Texel; 16]) -> [u8; 16] {
    let texels: [Rgb; 16] = texels.map(|[r, g, b, _]| [r, g, b].map(i32::from));
    let halves = |partition: Partition| {
        [
            fit(&texels, partition.first_subset),
            fit(&texels, !partition.first_subset),
        ]
    };
    let error = |fits: &[Fit; 2]| fits[0].error + fits[1].error;
    let left_and_right = halves(LEFT_AND_RIGHT);
    let top_and_bottom = halves(TOP_AND_BOTTOM);
    if error(&top_and_bottom) < error(&left_and_right) {
        packed(TOP_AND_BOTTOM, top_and_bottom)
    } else {
        packed(LEFT_AND_RIGHT, left_and_right)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    type Block = [Texel; 16];

    struct StoredBits {
        bits: u128,
        read: u32,
    }

    impl StoredBits {
        fn take(&mut self, count: u32) -> u32 {
            let value = (self.bits >> self.read) as u32 & ((1 << count) - 1);
            self.read += count;
            value
        }
    }

    fn stored_partition(block: &[u8; 16]) -> u32 {
        u32::from(u16::from_le_bytes([block[0], block[1]])) >> MODE_BITS & 0x3F
    }

    pub(crate) fn stored_colors(block: &[u8; 16]) -> [Rgb; 16] {
        let mut stored = StoredBits {
            bits: u128::from_le_bytes(*block),
            read: 0,
        };
        assert_eq!(stored.take(4), 0b1000, "the block is not in mode 3");
        let second_subset: u16 = match stored.take(6) {
            0 => 0xCCCC,
            13 => 0xFF00,
            partition => panic!("partition {partition} is never written"),
        };
        let mut endpoints = [[0i32; 3]; 4];
        for c in 0..3 {
            for endpoint in &mut endpoints {
                endpoint[c] = stored.take(7) as i32;
            }
        }
        for endpoint in &mut endpoints {
            let parity = stored.take(1) as i32;
            *endpoint = endpoint.map(|level| 2 * level + parity);
        }
        std::array::from_fn(|i| {
            let subset = usize::from(second_subset >> i & 1);
            let index = stored.take(if i == 0 || i == 15 { 1 } else { 2 });
            let weight = [0, 21, 43, 64][index as usize];
            let [first, second] = [endpoints[2 * subset], endpoints[2 * subset + 1]];
            std::array::from_fn(|c| ((64 - weight) * first[c] + weight * second[c] + 32) >> 6)
        })
    }

    fn worst_error(texels: &Block) -> i32 {
        let stored = stored_colors(&opaque_block(texels));
        texels
            .iter()
            .zip(stored)
            .flat_map(|(texel, stored)| {
                (0..3).map(move |c| (i32::from(texel[c]) - stored[c]).abs())
            })
            .fold(0, i32::max)
    }

    fn right(i: usize) -> bool {
        i % 4 >= 2
    }

    fn bottom(i: usize) -> bool {
        i >= 8
    }

    #[test]
    fn one_color_is_stored_within_one_level() {
        for color in [
            [0, 0, 0],
            [255, 255, 255],
            [10, 11, 12],
            [254, 1, 128],
            [77, 200, 3],
        ] {
            let [r, g, b] = color;
            assert!(worst_error(&[[r, g, b, 255]; 16]) <= 1, "{color:?}");
        }
    }

    #[test]
    fn a_flat_half_beside_a_two_color_half_is_stored_exactly_by_the_partition_between_them() {
        let flat = [10, 200, 30];
        for pair in [[[201, 5, 77], [41, 99, 255]], [[41, 99, 255], [201, 5, 77]]] {
            for flat_comes_second in [false, true] {
                for (split, partition) in [
                    (right as fn(usize) -> bool, LEFT_AND_RIGHT),
                    (bottom, TOP_AND_BOTTOM),
                ] {
                    let texels: Block = std::array::from_fn(|i| {
                        let [r, g, b] = if split(i) == flat_comes_second {
                            flat
                        } else {
                            pair[i % 2]
                        };
                        [r, g, b, 255]
                    });
                    let block = opaque_block(&texels);
                    assert_eq!(stored_partition(&block), partition.number);
                    assert_eq!(worst_error(&texels), 0, "{pair:?} {flat_comes_second}");
                }
            }
        }
    }

    #[test]
    fn the_four_shades_of_each_etc2_half_stay_within_two_levels() {
        let shades = |base: [i32; 3], modifiers: [i32; 4], i: usize| -> Texel {
            let shade = base.map(|value| (value + modifiers[(i * 7 + i / 4) % 4]).clamp(0, 255));
            [shade[0] as u8, shade[1] as u8, shade[2] as u8, 255]
        };
        for split in [right as fn(usize) -> bool, bottom] {
            let texels: Block = std::array::from_fn(|i| {
                if split(i) {
                    shades([40, 44, 90], [-8, -2, 2, 8], i)
                } else {
                    shades([100, 150, 200], [-17, -5, 5, 17], i)
                }
            });
            assert!(worst_error(&texels) <= 2, "{}", worst_error(&texels));
        }
    }

    #[test]
    fn each_half_keeps_its_own_line_of_colors() {
        let texels: Block = std::array::from_fn(|i| {
            let step = (i / 4) as u8 * 60;
            if right(i) {
                [step, 20, 255 - step, 255]
            } else {
                [30, 255 - step, step, 255]
            }
        });
        assert!(worst_error(&texels) <= 3, "{}", worst_error(&texels));
    }
}
