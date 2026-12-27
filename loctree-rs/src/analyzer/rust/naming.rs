//! Names of Tauri commands as the frontend sees them.

/// Determine the exposed command name from attribute and function name.
///
/// Only `rename = "..."` changes it. In Tauri `rename_all` sets the case of
/// the command's arguments and leaves the command name alone.
pub(super) fn exposed_command_name(attr_raw: &str, fn_name: &str) -> String {
    let inner = attr_raw
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();

    for part in inner.split(',') {
        if let Some((key, raw_val)) = part.split_once('=')
            && key.trim() == "rename"
        {
            let val = raw_val.trim().trim_matches(['"', '\'']);
            if !val.is_empty() {
                return val.to_string();
            }
        }
    }

    fn_name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exposed_command_name_explicit_rename() {
        assert_eq!(
            exposed_command_name(r#"(rename = "customName")"#, "original_fn"),
            "customName"
        );
    }

    #[test]
    fn test_exposed_command_name_ignores_rename_all() {
        assert_eq!(
            exposed_command_name(r#"(rename_all = "camelCase")"#, "get_user_data"),
            "get_user_data"
        );
    }

    #[test]
    fn test_exposed_command_name_empty() {
        assert_eq!(exposed_command_name("", "my_function"), "my_function");
    }
}
