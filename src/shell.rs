pub fn shell_single_quote(value: &str) -> String {
    value.replace('\'', r"'\''")
}
