//! Markdown 排版与应用层编辑历史共用的块组合。前、后用于定位两侧内容，值用于定位表格末行。

pub fn for_each_block_pair(mut check: impl FnMut(&str, &str, &str)) {
    const BLOCKS: &[&str] = &[
        "文",
        "# 文",
        "## 文",
        "### 文",
        "#### 文",
        "##### 文",
        "###### 文",
        "文\n====",
        "文\n----",
        "> 文",
        "> > 文",
        "- 文",
        "1. 文",
        "- [ ] 文",
        "- [x] 文",
        "> - 文",
        "- > 文",
        "```rust\n文\n```",
        "    文",
        "| 文 |\n| --- |\n| 值 |",
        "***",
        "$$x^2$$",
    ];
    const FRONT_MATTER: &str = "---\ntitle: 文\n---";
    for newline in ["\n", "\r\n"] {
        for first in BLOCKS.iter().copied().chain([FRONT_MATTER]) {
            let first = first.replace('文', "前").replace('\n', newline);
            for following in BLOCKS {
                let mut following = following.replace('文', "后").replace('\n', newline);
                if !following.contains('后') {
                    following.push_str(&format!("{newline}{newline}后"));
                }
                check(&first, &following, newline);
            }
        }
    }
}

pub fn block_end_cursor(first: &str) -> usize {
    if first.starts_with('前') { "前".len() } else { first.find('值').unwrap_or(first.len()) }
}

pub fn for_each_inline_pair(mut check: impl FnMut(&str, &str, &str)) {
    const INLINE: &[&str] = &[
        "**粗体**",
        "*斜体*",
        "~~删除~~",
        "`代码`",
        "[链接](page.md)",
        "$x^2$",
        "![图片](missing.png)",
        "前<br>续",
        "**粗体与 *斜体***",
    ];
    for newline in ["\n", "\r\n"] {
        for left in INLINE {
            let first = format!("这段中文足够长，能够在窄窗口中自动折行。{left}结尾");
            for right in INLINE {
                check(&first, &format!("后{right}"), newline);
            }
        }
    }
}

pub fn for_each_block_boundary(mut check: impl FnMut(&str, &str, &str)) {
    for newline in ["\n", "\r\n"] {
        for first in
            ["前", "# 前", "> 前", "> > 前", "- 前", "1. 前", "- [ ] 前", "- > 前", "> - 前"]
        {
            for following in [
                " \n后",
                "\t\n后",
                "\n后",
                "\n\n后",
                "\n \n后",
                "# 后",
                "```\n后\n```",
                "---\n后",
                "- 后",
                "> 后",
            ] {
                let suffix = format!("{newline}{}", following.replace('\n', newline));
                // 相邻引用行可同属一段，正文下的 --- 可构成 Setext 标题。
                if (first.contains('>') && following == "> 后")
                    || (first == "前" && following.starts_with("---"))
                {
                    continue;
                }
                check(first, &suffix, newline);
            }
        }
    }
}
