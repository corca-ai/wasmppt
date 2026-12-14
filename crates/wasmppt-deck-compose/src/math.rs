//! A closed Presentation MathML subset. Never copy input elements or attributes to Office XML.
use crate::xml_text;
use wasmppt_xml::{TokenKind, XmlDocument, decode_entities};

pub(crate) fn equation(source: &str, size: u32, color: u32) -> Option<String> {
    let doc = XmlDocument::parse(source.as_bytes().to_vec()).ok()?;
    let mut stack: Vec<(&str, Vec<String>, String)> = Vec::new();
    let mut result = None;
    let style = format!(
        r#"<a:rPr sz="{size}"><a:solidFill><a:srgbClr val="{color:06X}"/></a:solidFill></a:rPr>"#
    );
    if doc.tokens().len() > 4096 {
        return None;
    }
    for token in doc.tokens() {
        match &token.kind {
            TokenKind::Start {
                name,
                empty,
                attributes,
            } => {
                if name
                    .namespace
                    .is_some_and(|ns| doc.namespace(ns) != "http://www.w3.org/1998/Math/MathML")
                    || attributes.iter().any(|a| {
                        matches!(
                            a.name.local.as_str(),
                            "linethickness" | "bevelled" | "notation"
                        )
                    })
                {
                    return None;
                }
                let parent = stack.last().map(|top| top.0);
                if (name.local == "mtr") != (parent == Some("mtable"))
                    || (name.local == "mtd") != (parent == Some("mtr"))
                    || (name.local == "math") != parent.is_none()
                {
                    return None;
                }

                if stack.len() > 32 {
                    return None;
                }
                stack.push((&name.local, Vec::new(), String::new()));
                if !empty {
                    continue;
                }
            }
            TokenKind::Text => {
                let text = std::str::from_utf8(doc.source_range(token.range.clone())).ok()?;
                if let Some(top) = stack.last_mut() {
                    top.2.push_str(&decode_entities(text, 0).ok()?);
                }
                continue;
            }
            TokenKind::End { .. } => {}
            TokenKind::Comment => continue,
            _ => return None,
        }
        let (name, children, text) = stack.pop()?;
        let fragment = match (name, children.as_slice()) {
            ("math" | "mrow" | "mstyle" | "mtd", _) if text.trim().is_empty() => children.concat(),
            ("mi" | "mo" | "mn" | "mtext" | "ms", []) => {
                format!("<m:r>{style}<m:t>{}</m:t></m:r>", xml_text(&text))
            }
            ("mspace", []) => format!("<m:r>{style}<m:t> </m:t></m:r>"),
            ("mfrac", [a, b]) => format!("<m:f><m:num>{a}</m:num><m:den>{b}</m:den></m:f>"),
            ("msqrt", _) => format!(
                "<m:rad><m:radPr><m:degHide m:val=\"1\"/></m:radPr><m:deg/><m:e>{}</m:e></m:rad>",
                children.concat()
            ),
            ("mroot", [a, b]) => format!("<m:rad><m:deg>{b}</m:deg><m:e>{a}</m:e></m:rad>"),
            ("msup", [a, b]) => format!("<m:sSup><m:e>{a}</m:e><m:sup>{b}</m:sup></m:sSup>"),
            ("msub", [a, b]) => format!("<m:sSub><m:e>{a}</m:e><m:sub>{b}</m:sub></m:sSub>"),
            ("msubsup", [a, b, c]) => {
                format!("<m:sSubSup><m:e>{a}</m:e><m:sub>{b}</m:sub><m:sup>{c}</m:sup></m:sSubSup>")
            }
            ("munder", [base, lower]) => {
                format!("<m:limLow><m:e>{base}</m:e><m:lim>{lower}</m:lim></m:limLow>")
            }
            ("munderover", [base, lower, upper]) => format!(
                "<m:limUpp><m:e><m:limLow><m:e>{base}</m:e><m:lim>{lower}</m:lim></m:limLow></m:e><m:lim>{upper}</m:lim></m:limUpp>"
            ),
            ("mover", [base, upper]) => {
                format!("<m:limUpp><m:e>{base}</m:e><m:lim>{upper}</m:lim></m:limUpp>")
            }
            ("mtr", _) if !children.is_empty() => format!(
                "<m:mr>{}</m:mr>",
                children
                    .iter()
                    .map(|v| format!("<m:e>{v}</m:e>"))
                    .collect::<String>()
            ),
            ("mtable", _) => format!("<m:m>{}</m:m>", children.concat()),
            _ => return None,
        };
        if let Some(parent) = stack.last_mut() {
            parent.1.push(fragment);
        } else if name == "math" && result.is_none() && !fragment.is_empty() {
            result = Some(fragment);
        } else {
            return None;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::equation;

    #[test]
    fn nested_equations_retain_structure_and_escape_data() {
        let source = r#"<math><mfrac><msqrt><mi>x</mi></msqrt><msubsup><mi>n</mi><mn>1</mn><mn>2</mn></msubsup></mfrac><mtable><mtr><mtd><mo>&lt;</mo></mtd></mtr></mtable></math>"#;
        let result = equation(source, 2400, 0xffffff).unwrap();
        for expected in [
            "<m:f>",
            "<m:rad>",
            "<m:sSubSup>",
            "<m:m><m:mr><m:e>",
            "&lt;",
        ] {
            assert!(result.contains(expected));
        }
    }

    #[test]
    fn unsupported_or_invalid_equations_use_the_whole_fallback() {
        for source in [
            "<math><script>text</script></math>",
            "<math><mtr/></math>",
            "<math><mfrac><mn>1</mn></mfrac></math>",
            "<math><mi>ok</mi><merror/></math>",
        ] {
            assert!(equation(source, 1800, 0).is_none());
        }
    }
}
