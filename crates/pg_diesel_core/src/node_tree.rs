//! Borrows the tokens written by `PostgreSQL`'s `nodeToString`.

/// A stored expression value with borrowed scalar tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node<'text> {
    /// A tagged node with named fields.
    Record {
        /// The normalized node tag.
        kind: &'text str,
        /// Named values in serialization order.
        fields: Vec<(&'text str, Node<'text>)>,
    },
    /// List elements or consecutive values of one field.
    List(Vec<Node<'text>>),
    /// A scalar token retaining its escape sequences.
    Atom(&'text str),
}

impl Node<'_> {
    /// Returns the normalized tag of a record.
    #[must_use]
    pub fn kind(&self) -> Option<&str> {
        match self {
            Self::Record { kind, .. } => Some(kind),
            Self::List(_) | Self::Atom(_) => None,
        }
    }

    /// Finds a record field by its unprefixed name.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Record { fields, .. } => fields
                .iter()
                .find(|(field, _)| *field == name)
                .map(|(_, value)| value),
            Self::List(_) | Self::Atom(_) => None,
        }
    }

    /// Returns the original scalar token.
    #[must_use]
    pub fn atom(&self) -> Option<&str> {
        match self {
            Self::Atom(value) => Some(value),
            Self::Record { .. } | Self::List(_) => None,
        }
    }

    /// Returns list elements, treating `<>` as an empty list.
    #[must_use]
    pub fn list(&self) -> Option<&[Self]> {
        match self {
            Self::List(values) => Some(values),
            Self::Atom("<>") => Some(&[]),
            Self::Record { .. } | Self::Atom(_) => None,
        }
    }

    /// Removes named fields from every record in the tree.
    pub fn strip(&mut self, fields: &[&str]) {
        match self {
            Self::Record {
                fields: own_fields, ..
            } => {
                own_fields.retain(|(name, _)| !fields.contains(name));
                for (_, value) in own_fields {
                    value.strip(fields);
                }
            }
            Self::List(values) => {
                for value in values {
                    value.strip(fields);
                }
            }
            Self::Atom(_) => {}
        }
    }
}

/// A malformed node serialization.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// A required syntactic element is absent.
    #[error("expected {0} in node tree")]
    Expected(&'static str),
    /// A backslash has no following character.
    #[error("unfinished escape in node tree")]
    UnfinishedEscape,
}

/// A streaming tokenizer with one token of lookahead.
struct Reader<'text> {
    /// The unconsumed source after the lookahead token.
    remaining: &'text str,
    /// The next token to consume.
    token: Option<&'text str>,
}

impl<'text> Reader<'text> {
    /// Scans the next token without copying its text.
    fn advance(&mut self) -> Result<(), ParseError> {
        self.remaining = self.remaining.trim_start();
        let mut characters = self.remaining.char_indices();
        let Some((_, first)) = characters.next() else {
            self.token = None;
            return Ok(());
        };
        let mut end = first.len_utf8();
        if !matches!(first, '{' | '}' | '(' | ')' | '[' | ']') {
            let mut escaped = first == '\\';
            for (position, character) in characters {
                if !escaped
                    && (character.is_whitespace()
                        || matches!(character, '{' | '}' | '(' | ')' | '[' | ']'))
                {
                    break;
                }
                end = position + character.len_utf8();
                escaped = !escaped && character == '\\';
            }
            if escaped {
                return Err(ParseError::UnfinishedEscape);
            }
        }
        self.token = Some(&self.remaining[..end]);
        self.remaining = &self.remaining[end..];
        Ok(())
    }

    /// Consumes the lookahead token.
    fn take(&mut self) -> Result<&'text str, ParseError> {
        let token = self.token.ok_or(ParseError::Expected("a value"))?;
        self.advance()?;
        Ok(token)
    }

    /// Reads one scalar, record, or list.
    fn value(&mut self) -> Result<Node<'text>, ParseError> {
        match self.take()? {
            "{" => self.record(),
            "(" => self.sequence(")"),
            "[" => self.sequence("]"),
            ")" | "]" | "}" => Err(ParseError::Expected("a value")),
            token if token.starts_with(':') => Err(ParseError::Expected("a value")),
            token => Ok(Node::Atom(token)),
        }
    }

    /// Reads elements through the matching closing delimiter.
    fn sequence(&mut self, closing: &str) -> Result<Node<'text>, ParseError> {
        let mut children = Vec::new();
        loop {
            match self.token {
                Some(token) if token == closing => {
                    self.advance()?;
                    return Ok(Node::List(children));
                }
                Some(_) => children.push(self.value()?),
                None => return Err(ParseError::Expected("the end of the list")),
            }
        }
    }

    /// Reads a tagged record after its opening brace.
    fn record(&mut self) -> Result<Node<'text>, ParseError> {
        let kind = self.take()?;
        if matches!(kind, "{" | "}" | "(" | ")" | "[" | "]") || kind.starts_with(':') {
            return Err(ParseError::Expected("a node tag"));
        }
        let kind = current_tag(kind);
        let mut fields = Vec::new();
        loop {
            match self.token {
                Some("}") => {
                    self.advance()?;
                    return Ok(Node::Record { kind, fields });
                }
                Some(token) if token.starts_with(':') && token.len() > 1 => {
                    let name = &token[1..];
                    self.advance()?;
                    let first = self.value()?;
                    let value = match self.token {
                        Some("}") | None => first,
                        Some(token) if token.starts_with(':') => first,
                        Some(_) => {
                            // Datum fields contain a length followed by a byte array.
                            let mut values = vec![first];
                            while let Some(token) = self.token {
                                if token == "}" || token.starts_with(':') {
                                    break;
                                }
                                values.push(self.value()?);
                            }
                            Node::List(values)
                        }
                    };
                    fields.push((name, value));
                }
                _ => return Err(ParseError::Expected("a field or the end of the node")),
            }
        }
    }
}

/// Maps historical node tags to their current spellings.
fn current_tag(kind: &str) -> &str {
    match kind {
        "COLLATE" => "COLLATEEXPR",
        "CASE" => "CASEEXPR",
        "WHEN" => "CASEWHEN",
        "ARRAY" => "ARRAYEXPR",
        "ROW" => "ROWEXPR",
        "ROWCOMPARE" => "ROWCOMPAREEXPR",
        "COALESCE" => "COALESCEEXPR",
        "MINMAX" => "MINMAXEXPR",
        "NOTIFY" => "NOTIFYSTMT",
        "DECLARECURSOR" => "DECLARECURSORSTMT",
        "RTE" => "RANGETBLENTRY",
        kind => kind,
    }
}

/// Parses exactly one stored node value.
///
/// # Errors
///
/// Returns an error for malformed or trailing input.
pub fn parse(text: &str) -> Result<Node<'_>, ParseError> {
    let mut reader = Reader {
        remaining: text,
        token: None,
    };
    reader.advance()?;
    let node = reader.value()?;
    if reader.token.is_some() {
        return Err(ParseError::Expected("the end of the text"));
    }
    Ok(node)
}

/// Stored node parsing contracts.
#[cfg(test)]
mod tests {
    use super::{Node, parse};

    /// Expression fields retain nested calls and Datum bytes.
    #[test]
    fn reads_expression_nodes_and_datum_bytes() {
        let tree = parse(
            "{OPEXPR :opno 521 :opfuncid 147 :args ({FUNCEXPR :funcid 2108 :args ({CONST :consttype 23 :constisnull false :constvalue 4 [ 42 0 0 0 0 0 0 0 ]})})}",
        )
        .expect("expression tree");
        assert_eq!(tree.kind(), Some("OPEXPR"));
        assert_eq!(tree.field("opno").and_then(Node::atom), Some("521"));
        let arguments = tree.field("args").and_then(Node::list).expect("arguments");
        let function = &arguments[0];
        assert_eq!(function.kind(), Some("FUNCEXPR"));
        assert_eq!(function.field("funcid").and_then(Node::atom), Some("2108"));
        let arguments = function
            .field("args")
            .and_then(Node::list)
            .expect("arguments");
        let constant = &arguments[0];
        assert_eq!(constant.kind(), Some("CONST"));
        assert_eq!(constant.field("consttype").and_then(Node::atom), Some("23"));
        let datum = constant
            .field("constvalue")
            .and_then(Node::list)
            .expect("datum");
        assert_eq!(datum[0].atom(), Some("4"));
        let bytes = datum[1].list().expect("bytes");
        assert_eq!(bytes.len(), 8);
        assert_eq!(bytes[0].atom(), Some("42"));
    }

    /// Nested lists preserve empty lists and null pointers.
    #[test]
    fn reads_nested_lists_and_null_pointers() {
        let tree = parse("((i 1 2) () <> {CONST :constvalue <>})").expect("nested list");
        let children = tree.list().expect("list");
        assert_eq!(
            children[0].list().expect("integer list")[0].atom(),
            Some("i")
        );
        assert_eq!(children[1].list().expect("empty list"), []);
        assert_eq!(children[2].atom(), Some("<>"));
        assert_eq!(children[2].list().expect("null list"), []);
        assert_eq!(
            children[3].field("constvalue").and_then(Node::atom),
            Some("<>")
        );
        assert!(children[3].field("missing").is_none());
        assert!(tree.kind().is_none());
        assert!(tree.atom().is_none());
        assert!(tree.field("missing").is_none());
    }

    /// Escaped scalar tokens borrow the original source.
    #[test]
    fn borrows_escaped_tokens_verbatim() {
        let text = String::from(r"{TOKEN :value some\ text\(\)\{\}\[\]\\\:é}");
        let tree = parse(&text).expect("escaped token");
        let value = tree.field("value").and_then(Node::atom).expect("atom");
        assert_eq!(value, r"some\ text\(\)\{\}\[\]\\\:é");
        assert_eq!(value.as_ptr(), text[14..].as_ptr());
    }

    /// Historical tags use their current spellings.
    #[test]
    fn normalizes_legacy_node_tags() {
        assert_eq!(parse("{CASE}").expect("node").kind(), Some("CASEEXPR"));
        assert_eq!(parse("{RTE}").expect("node").kind(), Some("RANGETBLENTRY"));
    }

    /// Stripping reaches nested records and preserves retained borrowed values.
    #[test]
    fn strips_nested_fields() {
        let text = "{ROOT :location 1 :items ({CHILD :location 2 :value kept}) :datum 4 [ 1 2 ]}";
        let mut tree = parse(text).expect("tree");
        tree.strip(&["location"]);
        assert_eq!(
            tree,
            parse("{ROOT :items ({CHILD :value kept}) :datum 4 [ 1 2 ]}").expect("tree")
        );
        let value = tree.field("items").and_then(Node::list).expect("items")[0]
            .field("value")
            .and_then(Node::atom)
            .expect("value");
        assert_eq!(
            value.as_ptr(),
            text[text.find("kept").expect("token")..].as_ptr()
        );
    }

    /// Incomplete and mismatched structures are rejected.
    #[test]
    fn rejects_malformed_trees() {
        for text in [
            "",
            " ",
            "{",
            "{}",
            "{:field 1}",
            "{(}",
            "{NODE",
            "{NODE value}",
            "{NODE :}",
            "{NODE :field}",
            "{NODE :field :other 1}",
            "(1",
            "[1",
            "(1]",
            "[1)",
            "}",
            ")",
            "]",
            "1 2",
            "{NODE} trailing",
            "dangling\\",
            "{NODE :field 4 [ 1 2 }",
        ] {
            assert!(parse(text).is_err(), "accepted {text:?}");
        }
    }
}
