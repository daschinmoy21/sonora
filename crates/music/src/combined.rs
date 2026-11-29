//! Ids of the "All accounts" provider, which shows every signed-in account as one library. Each
//! id it hands out carries the account it came from in front, as `slug|id`, so a call on it goes
//! back to that account.

/// The slug "All accounts" goes by.
pub const SLUG: &str = "combined";

const SEPARATOR: char = '|';

/// The id of `id` from account `slug`, as "All accounts" hands it out.
pub fn join(slug: &str, id: &str) -> String {
    format!("{slug}{SEPARATOR}{id}")
}

/// The account an "All accounts" id came from and the id that account knows it by. `None` for
/// any other id. A slug never holds the separator, so the first one splits them.
pub fn split(id: &str) -> Option<(&str, &str)> {
    let (slug, inner) = id.split_once(SEPARATOR)?;
    (!slug.is_empty() && !inner.is_empty()).then_some((slug, inner))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_splits_back_into_its_account_and_own_id() {
        let id = join("subsonic-2", "spotify:track:1|odd");
        assert_eq!(split(&id), Some(("subsonic-2", "spotify:track:1|odd")));
        assert_eq!(split("plain"), None);
        assert_eq!(split("|x"), None);
    }
}
