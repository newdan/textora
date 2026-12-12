mod destination;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use notora_core::{MarkdownPathReference, Workspace, extract_markdown_path_references};
use pulldown_cmark::{CowStr, Event, LinkType, Parser, Tag, TagEnd};

use crate::conversion::writeback::markdown_options;
use crate::engine::{Baseline, Resource};
use crate::store::Error;

use super::super::publication::relative_link;
use destination::Destination;

pub(super) struct Relocated {
    pub markdown: String,
    pub targets: HashSet<PathBuf>,
}

pub(in crate::engine) struct AttachmentPaths<'a> {
    pub confirmed: HashSet<&'a Path>,
    pub archived: HashSet<&'a Path>,
}

impl<'a> AttachmentPaths<'a> {
    pub(in crate::engine) fn for_binding(binding: &'a Baseline, archived: &'a [Resource]) -> Self {
        let confirmed: HashSet<_> = binding
            .resources
            .iter()
            .map(|file| file.relative_path.as_path())
            .chain(binding.local_attachment_aliases.iter().map(|file| file.local_path.as_path()))
            .collect();
        let archived = archived
            .iter()
            .map(|resource| resource.relative_path.as_path())
            .filter(|path| !confirmed.contains(path))
            .collect();
        Self { confirmed, archived }
    }

    pub(in crate::engine) fn is_empty(&self) -> bool {
        self.confirmed.is_empty() && self.archived.is_empty()
    }
}

pub(in crate::engine) fn has_current_link_target(workspace: &Workspace, relative: &Path) -> bool {
    let Ok(absolute) = workspace.resolve_relative_path(relative) else { return true };
    absolute != workspace.root().join(relative)
        || !absolute
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

struct InlineLink<'a> {
    span: Range<usize>,
    label_end: usize,
    decoded: CowStr<'a>,
    target: &'a Path,
}

pub(super) fn relocate(
    markdown: &str,
    source: &Path,
    destination: &Path,
    attachments: &HashSet<&Path>,
) -> Result<Option<Relocated>, Error> {
    let parent = destination.parent().ok_or(Error::InvalidDirectory)?;
    if attachments.is_empty() || source.parent() == Some(parent) {
        return Ok(None);
    }
    rewrite(markdown, source, parent, |path| attachments.contains(path).then(|| path.to_owned()))
}

pub(in crate::engine) fn relocate_later_save(
    original: &str,
    saved: &str,
    source: &Path,
    destination: &Path,
    paths: &AttachmentPaths<'_>,
    preserve_target: impl Fn(&Path) -> bool,
) -> Result<Option<String>, Error> {
    let attachments = paths.confirmed.union(&paths.archived).copied().collect();
    let original_references = attachment_references(source, original, &paths.confirmed);
    let saved_references = attachment_references(source, saved, &attachments);
    let original_markup = original_references.iter().map(|link| {
        (link.kind, &link.target_relative_path, &original[link.source_byte_range.clone()])
    });
    let saved_markup = saved_references
        .iter()
        .filter(|link| paths.confirmed.contains(link.target_relative_path.as_path()))
        .map(|link| {
            (link.kind, &link.target_relative_path, &saved[link.source_byte_range.clone()])
        });
    if !original_markup.eq(saved_markup) {
        return Ok(None);
    }
    let original_targets: HashMap<_, _> = saved_references
        .iter()
        .map(|link| (&link.source_byte_range, &link.target_relative_path))
        .collect();
    let destination_references = extract_markdown_path_references(destination, saved);
    if destination_references.iter().any(|link| {
        original_targets.get(&link.source_byte_range).is_some_and(|target| {
            *target != &link.target_relative_path
                && (paths.archived.contains(link.target_relative_path.as_path())
                    || preserve_target(&link.target_relative_path))
        })
    }) {
        return Ok(None);
    }
    let Some(relocated) = relocate(saved, source, destination, &attachments)? else {
        return Ok(None);
    };
    let relocated_references =
        attachment_references(destination, &relocated.markdown, &attachments);
    let mut expected_references = saved_references
        .iter()
        .chain(destination_references.iter().filter(|link| {
            paths.archived.contains(link.target_relative_path.as_path())
                && !original_targets.contains_key(&link.source_byte_range)
        }))
        .collect::<Vec<_>>();
    expected_references.sort_by_key(|link| link.source_byte_range.start);
    let saved_targets =
        expected_references.iter().map(|link| (link.kind, &link.target_relative_path));
    let relocated_targets =
        relocated_references.iter().map(|link| (link.kind, &link.target_relative_path));
    Ok(saved_targets.eq(relocated_targets).then_some(relocated.markdown))
}

fn attachment_references(
    source: &Path,
    markdown: &str,
    attachments: &HashSet<&Path>,
) -> Vec<MarkdownPathReference> {
    extract_markdown_path_references(source, markdown)
        .into_iter()
        .filter(|link| attachments.contains(link.target_relative_path.as_path()))
        .collect()
}

pub(in crate::engine) fn retarget(
    markdown: &str,
    source: &Path,
    destination: &Path,
    attachments: &HashMap<PathBuf, PathBuf>,
) -> Result<String, Error> {
    let parent = destination.parent().ok_or(Error::InvalidDirectory)?;
    let rewritten = rewrite(markdown, source, parent, |path| attachments.get(path).cloned())?
        .map_or_else(|| markdown.to_owned(), |result| result.markdown);
    let expected = extract_markdown_path_references(source, markdown).into_iter().map(|link| {
        let target = attachments
            .get(&link.target_relative_path)
            .cloned()
            .unwrap_or(link.target_relative_path);
        (link.kind, target)
    });
    let actual = extract_markdown_path_references(destination, &rewritten)
        .into_iter()
        .map(|link| (link.kind, link.target_relative_path));
    if !actual.eq(expected) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "无法安全重写副本的附件引用",
        )
        .into());
    }
    Ok(rewritten)
}

fn rewrite(
    markdown: &str,
    source: &Path,
    parent: &Path,
    target: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<Option<Relocated>, Error> {
    let references: HashMap<_, _> = extract_markdown_path_references(source, markdown)
        .into_iter()
        .filter_map(|reference| {
            target(&reference.target_relative_path).map(|path| (reference.source_byte_range, path))
        })
        .collect();
    let mut replacements = BTreeMap::new();
    let mut targets = HashSet::new();
    for (source, target) in attachment_locations(markdown, &references) {
        let (range, replacement) = source.replace_path(markdown, relative_link(parent, target)?);
        if markdown[range.clone()] != replacement {
            replacements.insert(range.start, (range.end, replacement));
            targets.insert(target.to_owned());
        }
    }
    if replacements.is_empty() {
        return Ok(None);
    }
    let mut relocated = markdown.to_owned();
    for (start, (end, replacement)) in replacements.into_iter().rev() {
        relocated.replace_range(start..end, &replacement);
    }
    Ok(Some(Relocated { markdown: relocated, targets }))
}

fn attachment_locations<'a>(
    markdown: &'a str,
    references: &'a HashMap<Range<usize>, PathBuf>,
) -> Vec<(Destination, &'a Path)> {
    let mut paths = Vec::new();
    let mut inline = Vec::<InlineLink<'_>>::new();
    let mut in_table = false;
    let mut events = Parser::new_ext(markdown, markdown_options()).into_offset_iter();
    while let Some((event, span)) = events.next() {
        match event {
            Event::Start(Tag::Table(_)) => in_table = true,
            Event::End(TagEnd::Table) => in_table = false,
            _ => {}
        }
        if matches!(event, Event::End(TagEnd::Link | TagEnd::Image))
            && inline.last().is_some_and(|link| link.span == span)
        {
            let link = inline.pop().expect("对应的内联链接已入栈");
            if let Some(range) = destination::inline_path(
                markdown,
                link.label_end..span.end,
                &link.decoded,
                in_table,
            ) {
                paths.push((range, link.target));
            }
            continue;
        }
        if let Some(parent) = inline.last_mut() {
            parent.label_end = parent.label_end.max(span.end);
        }
        let Some(target) = references.get(&span) else { continue };
        let (Event::Start(Tag::Image { link_type, dest_url, id, .. })
        | Event::Start(Tag::Link { link_type, dest_url, id, .. })) = event
        else {
            continue;
        };
        if let Some(range) = Destination::borrowed(markdown, &dest_url) {
            paths.push((range, target.as_path()));
        } else if link_type == LinkType::Inline {
            inline.push(InlineLink { label_end: span.start, span, decoded: dest_url, target });
        } else if let Some(definition) = events.reference_definitions().get(&id)
            && let Some(range) =
                destination::reference_path(markdown, definition.span.clone(), &dest_url)
        {
            paths.push((range, target.as_path()));
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_save_rebases_old_archive_links_and_keeps_links_already_spelled_for_the_destination()
    {
        let source = Path::new("原目录/会.md");
        let destination = Path::new("新目录/子目录/会.md");
        let original = "NAS 正文\n";
        let archived = Path::new("Note Station 资源/笔记/原件.png");
        let paths =
            AttachmentPaths { confirmed: HashSet::new(), archived: HashSet::from([archived]) };
        let saved = "![以前的旧链接](<../Note Station 资源/笔记/原件.png>)\n\n![已改用新地址](<../../Note Station 资源/笔记/原件.png>)\n";
        let moved = relocate_later_save(original, saved, source, destination, &paths, |_| false)
            .expect("可核对移动后的全部归档链接")
            .expect("旧链接需要调整");
        let references = extract_markdown_path_references(destination, &moved);
        assert_eq!(references.len(), 2);
        assert!(references.iter().all(|reference| reference.target_relative_path == archived));
        let already_correct = "![已改用新地址](<../../Note Station 资源/笔记/原件.png>)";
        assert!(moved.contains(already_correct));

        let other_file = Path::new("新目录/Note Station 资源/笔记/原件.png");
        assert!(
            relocate_later_save(original, saved, source, destination, &paths, |path| path
                == other_file)
            .expect("可核对目标目录中的另一个文件")
            .is_none()
        );
    }

    #[test]
    fn relocation_changes_only_the_path_in_inline_and_shared_reference_destinations() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/子目录/文稿.md");
        let attachment = Path::new("原目录/report.pdf");
        let input = "[**正文**](<report.pdf#p2> \"标题\") [引用][原件] ![图][原件]\n\n\
            [原件]: report.pdf?download=1 \"附件\"\n\n\
            `[代码](report.pdf)` [外部](https://example.com/report.pdf) [其他](other.pdf)\n";
        let moved = relocate(input, source, destination, &HashSet::from([attachment]))
            .expect("能够重定位已确认的附件路径")
            .expect("重定位后 Markdown 有更新");
        let expected_url =
            relative_link(destination.parent().expect("目标路径有父目录"), attachment)
                .expect("生成编码路径");
        assert_eq!(
            moved.markdown,
            input
                .replace("<report.pdf#p2>", &format!("<{expected_url}#p2>"))
                .replace("report.pdf?download=1", &format!("{expected_url}?download=1"))
        );
    }

    #[test]
    fn relocation_updates_escaped_inline_destinations_and_preserves_their_suffixes() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/子目录/文稿.md");
        let report = Path::new("原目录/R&D.pdf");
        let screenshot = Path::new("原目录/报告(终稿).png");
        let input = "[**正文** `](fake)`](<R&amp;D.pdf?download=1&amp;name=zh#页> \"保留标题\")\n\n\
            ![图](报告\\(终稿\\).png\\#图 \"保留图片标题\")\n\n\
            `![图](报告\\(终稿\\).png)` [其他](other.pdf)\n";
        let moved = relocate(input, source, destination, &HashSet::from([report, screenshot]))
            .expect("可以重定位解析过的源路径")
            .expect("转义后的附件仍要重定位");
        let parent = destination.parent().expect("目标目录");
        assert_eq!(
            moved.markdown,
            input
                .replace(
                    "R&amp;D.pdf?",
                    &format!("{}?", relative_link(parent, report).expect("编码 PDF 路径"))
                )
                .replace(
                    "报告\\(终稿\\).png\\#",
                    &format!("{}\\#", relative_link(parent, screenshot).expect("编码图片路径"))
                )
        );
    }

    #[test]
    fn relocation_changes_an_escaped_reference_definition_once() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/子目录/文稿.md");
        let attachment = Path::new("原目录/R&D.pdf");
        let input =
            "[第一处][包\\]] ![第二处][包\\]]\n\n[包\\]]: <R&amp;D.pdf&#35;页> \"保留定义标题\"\n";
        let moved = relocate(input, source, destination, &HashSet::from([attachment]))
            .expect("可以重定位定义中的附件")
            .expect("共享定义必须改写");
        let url = relative_link(destination.parent().expect("目标目录"), attachment)
            .expect("编码附件路径");
        assert_eq!(moved.markdown, input.replace("R&amp;D.pdf&#35;", &format!("{url}&#35;")));
        let targets = extract_markdown_path_references(destination, &moved.markdown);
        assert_eq!(targets.len(), 2);
        assert!(targets.iter().all(|reference| reference.target_relative_path == attachment));
    }

    #[test]
    fn a_link_around_an_image_keeps_both_destinations_in_a_quoted_paragraph() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/子目录/文稿.md");
        let image = Path::new("原目录/图&表.png");
        let report = Path::new("原目录/R&D.pdf");
        let input = "> [![图](<图&amp;表.png?x=1>)](\n>   <R&amp;D.pdf&quest;open=1> \"标题\")\n";
        let moved = relocate(input, source, destination, &HashSet::from([image, report]))
            .expect("保留引用块的结构")
            .expect("应为内外两个附件生成新路径");
        let parent = destination.parent().expect("目标目录");
        assert_eq!(
            moved.markdown,
            input
                .replace("图&amp;表.png", &relative_link(parent, image).expect("编码图路径"))
                .replace("R&amp;D.pdf", &relative_link(parent, report).expect("编码附件路径"))
        );
    }

    #[test]
    fn a_bare_path_and_suffix_can_share_parentheses_without_losing_the_link_or_title() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/文稿.md");
        let attachment = Path::new("原目录/report.pdf(");
        let escaped_attachment = Path::new("原目录/R&D.pdf(");
        let input = "[资料](report.pdf(?x=1) \"内联标题\") [引用][附件] [实体](R&amp;D.pdf(#页) \"实体标题\")\n\n\
            [附件]: report.pdf(?x=1) \"引用标题\"\n";
        let moved =
            relocate(input, source, destination, &HashSet::from([attachment, escaped_attachment]))
                .expect("保留裸链接的语义")
                .expect("两种附件路径都需要重定位");
        let parent = destination.parent().expect("目标目录");
        assert_eq!(
            moved.markdown,
            input
                .replace(
                    "report.pdf(?x=1)",
                    &format!("<{}?x=1)>", relative_link(parent, attachment).expect("编码路径"))
                )
                .replace(
                    "R&amp;D.pdf(#页)",
                    &format!(
                        "<{}#页)>",
                        relative_link(parent, escaped_attachment).expect("编码路径")
                    )
                )
        );
    }

    #[test]
    fn an_escaped_table_pipe_does_not_prevent_path_relocation() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/文稿.md");
        let attachment = Path::new("原目录/R&D.pdf");
        let input = "| 资源 |\n| --- |\n| [资料](R&amp;D.pdf?q=\\\\|foo) |\n";
        let moved = relocate(input, source, destination, &HashSet::from([attachment]))
            .expect("表格语义可确认")
            .expect("表格中的普通附件路径也应重定位");
        let expected = relative_link(destination.parent().expect("目标目录"), attachment)
            .expect("编码附件路径");
        assert_eq!(moved.markdown, input.replace("R&amp;D.pdf", &expected));
    }

    #[test]
    fn a_trailing_backslash_cannot_escape_new_destination_delimiters() {
        let source = Path::new("原目录/文稿.md");
        let destination = Path::new("新目录/文稿.md");
        let attachment = Path::new("原目录/report.pdf(");
        let input = r#"[资料](report.pdf(?x=1)\ "标题")"#;
        let moved = relocate(input, source, destination, &HashSet::from([attachment]))
            .expect("可以在保留反斜杠时重定位")
            .expect("附件路径应更新");
        let parsed = extract_markdown_path_references(destination, &moved.markdown);
        assert_eq!(parsed[0].target_relative_path, attachment);
        assert!(moved.markdown.ends_with(r#"?x=1)\\> "标题")"#));
    }
}
