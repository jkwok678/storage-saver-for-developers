//! What the user is told about their responsibility for what they delete.

use crate::paths::Os;

/// Shown in every prompt that confirms a deletion.
pub const REMINDER: &str = "Check first: you are responsible for what you delete.";

/// The full text, shown in Settings. The README has the same terms.
pub fn full(os: Os) -> String {
    format!(
        "Be careful about what you delete. Safety labels and AI suggestions can be wrong, so check \
         each item and back up anything important first. Emptying the {} and removing Docker items \
         cannot be undone. Storage Saver is provided as is, without warranty. You are responsible \
         for what you delete, and to the extent the law allows, its authors are not liable for \
         lost data or other damage.",
        os.trash_name()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_full_text_names_the_trash_of_each_system() {
        assert!(full(Os::Mac).contains("Emptying the Trash"));
        assert!(full(Os::Windows).contains("Emptying the Recycle Bin"));
    }
}
