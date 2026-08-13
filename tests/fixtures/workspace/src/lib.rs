pub fn classify(value: u8) -> &'static str {
    if value == 0 {
        "zero"
    } else if value.is_multiple_of(2) {
        "even"
    } else {
        "odd"
    }
}

pub fn inline_branch(flag: bool) -> u8 {
    if flag { 1 } else { 2 }
}

#[cfg(test)]
mod tests {
    use super::{classify, inline_branch};

    #[test]
    fn overlapping_zero_test() {
        assert_eq!(classify(0), "zero");
        assert_eq!(inline_branch(true), 1);
    }

    #[test]
    fn overlapping_even_test() {
        assert_eq!(classify(2), "even");
        assert_eq!(inline_branch(true), 1);
    }

    #[test]
    fn uniquely_covers_odd_branch() {
        assert_eq!(classify(3), "odd");
        assert_eq!(inline_branch(false), 2);
    }

    #[test]
    #[ignore]
    fn ignored_test_is_not_part_of_discovery() {
        assert_eq!(classify(5), "odd");
    }
}
