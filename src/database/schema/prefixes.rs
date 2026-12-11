pub const COMMIT_FAMILY: &str = "commit";
pub const COMMIT_COUNT_FAMILY: &str = "commit_count";
pub const REPOSITORY_FAMILY: &str = "repository";
pub const TAG_FAMILY: &str = "tag";
pub const REFERENCE_FAMILY: &str = "repository_refs";

/// Every column family that the index has.
pub const FAMILIES: [&str; 5] = [
    COMMIT_FAMILY,
    COMMIT_COUNT_FAMILY,
    REPOSITORY_FAMILY,
    TAG_FAMILY,
    REFERENCE_FAMILY,
];

pub fn prefix_delete_range_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for byte in end.iter_mut().rev() {
        if *byte < 0xFF {
            *byte += 1;
            return Some(end);
        }
        *byte = 0;
    }
    None
}
