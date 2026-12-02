use std::iter::Chain;


/// returns (offset_in_a, offset_in_b, length)
pub fn longest_common_substring<T: Eq + std::fmt::Debug>(a: &[T], b: &[T]) -> (usize, usize, usize) {
    for b_len in (1..=b.len()).rev() {
        for (b_offset, b_part) in b.windows(b_len).enumerate() {
            for (a_offset, a_part) in a.windows(b_len).enumerate().rev() {
                if a_part == b_part {
                    return (a_offset, b_offset, b_len)
                }
            }
        }
    }

    return (0, 0, 0)
}

pub fn argmax<T: PartialOrd>(i: impl Iterator<Item = T>) -> Option<usize> {
    i.enumerate().max_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).map(|v| v.0)
}

#[cfg(test)]
mod test {
    use super::longest_common_substring;

    #[test]
    fn test_lcs() {
        macro_rules! test {
            ($a:expr, $b:expr, $res:expr $(, $swapped_res:expr)*) => {
                let a = $a.chars().collect::<Vec<_>>();
                let b = $b.chars().collect::<Vec<_>>();
                let res = $res;
                assert_eq!(longest_common_substring(&a, &b), res);

                #[allow(unused)]
                let the_swapped_res = (res.1, res.0, res.2);
                $(
                    let the_swapped_res = $swapped_res;
                )*
                assert_eq!(longest_common_substring(&b, &a), the_swapped_res);
            }
        }


        test!("riea", "ea", (2, 0, 2));
        test!("riea", "", (0, 0, 0));
        test!("tra riea", "kria.lol", (4, 1, 2));

        test!("rororo", "ro", (4, 0, 2), (0, 0, 2));
    }
}
