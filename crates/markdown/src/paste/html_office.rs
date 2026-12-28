use super::{
    ElementRef, ListKind, RichBlock, Url, apply_element_semantics_to_blocks, element_is_hidden,
    inlines_have_visible_content, normalize_flow_content, parse_inline_node, visible_text,
};

const WORD_MAX_LEVEL: usize = 9;
const MARKDOWN_MAX_ORDERED_DIGITS: usize = 9;

pub(super) struct OfficeItem {
    level: usize,
    kind: ListKind,
    body: Vec<RichBlock>,
}

pub(super) fn parse_item(element: ElementRef<'_>, base_url: Option<&Url>) -> Option<OfficeItem> {
    if element.name() != "p" {
        return None;
    }
    let level = list_level(element)?;
    let mut children = element
        .children()
        .skip_while(|child| child.as_text().is_some_and(|text| text.trim().is_empty()));
    let marker = children.next()?.as_element()?;
    if !is_marker_span(marker) {
        return None;
    }
    let text = visible_text(marker.as_node());
    let kind = marker_kind(text.trim())?;
    let mut content = children.flat_map(|node| parse_inline_node(node, base_url)).collect();
    normalize_flow_content(&mut content);
    if !inlines_have_visible_content(&content) {
        return None;
    }
    let body = apply_element_semantics_to_blocks(element, vec![RichBlock::Paragraph(content)]);
    Some(OfficeItem { level, kind, body })
}

// Do not discard links, image alternatives or line breaks as part of a marker.
fn is_marker_span(element: ElementRef<'_>) -> bool {
    element.name() == "span"
        && !element_is_hidden(element)
        && element.child_elements().all(is_marker_span)
}

fn list_level(element: ElementRef<'_>) -> Option<usize> {
    for declaration in element.attr("style").unwrap_or_default().split(';') {
        let Some((property, value)) = declaration.split_once(':') else { continue };
        if property.trim().eq_ignore_ascii_case("mso-list") {
            let level = value
                .split_ascii_whitespace()
                .find_map(|word| word.strip_prefix("level"))?
                .parse()
                .ok()?;
            return (1..=WORD_MAX_LEVEL).contains(&level).then_some(level);
        }
    }
    // WebKit strips mso-list but keeps the paragraph class and the separate marker span.
    element
        .attr("class")?
        .split_ascii_whitespace()
        .any(|name| {
            matches!(
                name,
                "MsoListParagraph"
                    | "MsoListParagraphCxSpFirst"
                    | "MsoListParagraphCxSpMiddle"
                    | "MsoListParagraphCxSpLast"
            )
        })
        .then_some(1)
}

fn marker_kind(marker: &str) -> Option<ListKind> {
    if matches!(marker, "•" | "·" | "▪" | "◦" | "●" | "-" | "\u{f0b7}") {
        return Some(ListKind::Unordered);
    }
    let digits = marker.strip_suffix(['.', ')'])?;
    if (digits.len() > 1 && digits.starts_with('0'))
        || digits.len() > MARKDOWN_MAX_ORDERED_DIGITS
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(ListKind::Ordered { start: digits.parse().ok()? })
}

pub(super) fn flush(pending: &mut Vec<OfficeItem>, blocks: &mut Vec<RichBlock>) {
    let mut items = pending.drain(..).peekable();
    while let Some(item) = items.peek() {
        let level = item.level;
        append_level(&mut items, level, blocks);
    }
}

fn append_level(
    items: &mut std::iter::Peekable<impl Iterator<Item = OfficeItem>>,
    level: usize,
    blocks: &mut Vec<RichBlock>,
) {
    let mut lists = Vec::new();
    while let Some(item) = items.next_if(|item| item.level == level) {
        let mut body = item.body;
        while let Some(child) = items.peek().filter(|child| child.level > level) {
            let child_level = child.level;
            append_level(items, child_level, &mut body);
        }
        if let Some(RichBlock::List { kind, items }) = lists.last_mut()
            && kind.continues_with(item.kind, items.len())
        {
            items.push(body);
        } else {
            lists.push(RichBlock::List { kind: item.kind, items: vec![body] });
        }
    }
    blocks.append(&mut lists);
}
