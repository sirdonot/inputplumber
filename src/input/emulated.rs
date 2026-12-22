//! Which gamepad InputPlumber presents to games, when it is overridden at runtime.

/// Target devices that present a gamepad to games. Steam Deck targets are not
/// included because they are tied to Steam.
const GAMEPAD_TARGETS: [&str; 9] = [
    "ds5",
    "ds5-edge",
    "hori-steam",
    "8bitdo-u2",
    "gamepad",
    "xb360",
    "xbox-elite",
    "xbox-series",
    "unified-gamepad",
];

/// Returns true if the given target device id can be chosen as the emulated gamepad
pub fn is_gamepad_target(id: &str) -> bool {
    GAMEPAD_TARGETS.contains(&id)
}

/// Replaces the gamepad in a list of target devices with the preferred one.
/// Lists without a gamepad, and lists when nothing is preferred, stay as they are.
pub fn with_emulated_gamepad(targets: Vec<String>, preferred: Option<&str>) -> Vec<String> {
    let Some(preferred) = preferred else {
        return targets;
    };

    let mut result = Vec::with_capacity(targets.len());
    let mut replaced = false;
    for target in targets {
        if !is_gamepad_target(&target) {
            result.push(target);
        } else if !replaced {
            result.push(preferred.to_string());
            replaced = true;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn replaces_the_gamepad() {
        let targets = list(&["ds5", "mouse", "keyboard"]);
        assert_eq!(
            with_emulated_gamepad(targets, Some("xb360")),
            list(&["xb360", "mouse", "keyboard"])
        );
    }

    #[test]
    fn keeps_the_list_without_a_preference() {
        let targets = list(&["ds5", "mouse"]);
        assert_eq!(with_emulated_gamepad(targets.clone(), None), targets);
    }

    #[test]
    fn does_not_add_a_gamepad() {
        let targets = list(&["mouse", "keyboard"]);
        assert_eq!(with_emulated_gamepad(targets.clone(), Some("xb360")), targets);
    }

    #[test]
    fn keeps_steam_deck_targets() {
        let targets = list(&["deck-uhid", "mouse"]);
        assert_eq!(with_emulated_gamepad(targets.clone(), Some("xb360")), targets);
    }

    #[test]
    fn only_one_gamepad_remains() {
        let targets = list(&["ds5", "xbox-series", "mouse"]);
        assert_eq!(
            with_emulated_gamepad(targets, Some("xb360")),
            list(&["xb360", "mouse"])
        );
    }
}
