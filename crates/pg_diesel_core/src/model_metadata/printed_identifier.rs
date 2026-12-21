//! Identifiers as the server prints them.

use sqlparser::ast::Ident;

/// Reads `printed`, an identifier the server quoted as `quote_ident` does,
/// as the identifier it names.
///
/// The server quotes an identifier only when reading it bare would name
/// another, doubling the embedded quotes, so `"App"` names the one schema
/// `App` and `""` the zero-length name.
pub(crate) fn printed_identifier(printed: &str) -> Ident {
    match (printed.chars().next(), printed.chars().next_back()) {
        (Some('"'), Some('"')) if printed.len() >= 2 => {
            let inner = &printed[1..printed.len() - 1];
            Ident::with_quote('"', inner.replace("\"\"", "\""))
        }
        _ => Ident::new(printed),
    }
}
