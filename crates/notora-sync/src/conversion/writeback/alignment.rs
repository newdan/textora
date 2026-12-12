use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use pulldown_cmark::Event;

use super::WritebackError;
use super::markdown::{
    MarkdownBlock, canonical_events_with_file_links, normalize_image_destination,
};

const MAX_ALIGNMENT_CELLS: usize = 4_000_000;

pub(super) fn align_blocks(
    old: &[MarkdownBlock<'_>],
    new: &[MarkdownBlock<'_>],
    edited_image_urls: &BTreeMap<String, String>,
    edited_file_links: &BTreeSet<String>,
) -> Result<Vec<(usize, usize)>, WritebackError> {
    let (old_ids, new_ids) = block_ids(old, new, edited_image_urls, edited_file_links);
    let anchors = align(&old_ids, &new_ids)?;
    reject_moved_blocks(&old_ids, &new_ids, &anchors)?;
    Ok(anchors)
}

fn block_ids<'a>(
    old: &[MarkdownBlock<'a>],
    new: &[MarkdownBlock<'a>],
    edited_image_urls: &'a BTreeMap<String, String>,
    edited_file_links: &BTreeSet<String>,
) -> (Vec<usize>, Vec<usize>) {
    let mut buckets: HashMap<u64, Vec<(Vec<Event<'a>>, usize)>> = HashMap::new();
    let mut next_id = 0;
    let original_file_links = BTreeSet::new();
    let mut intern = |block: &MarkdownBlock<'a>, edited: bool| {
        let file_links = if edited { edited_file_links } else { &original_file_links };
        let events = canonical_events_with_file_links(block.text, file_links)
            .map(|mut event| {
                if edited {
                    normalize_image_destination(&mut event, edited_image_urls);
                }
                event
            })
            .collect::<Vec<_>>();
        let candidates = buckets.entry(block_hash(&events)).or_default();
        if let Some((_, id)) = candidates.iter().find(|(known, _)| *known == events) {
            return *id;
        }
        let id = next_id;
        next_id += 1;
        candidates.push((events, id));
        id
    };
    let old = old.iter().map(|block| intern(block, false)).collect();
    let new = new.iter().map(|block| intern(block, true)).collect();
    (old, new)
}

fn block_hash(events: &[Event<'_>]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for event in events {
        std::mem::discriminant(event).hash(&mut hasher);
        if let Event::Text(text) | Event::Code(text) = event {
            text.as_ref().hash(&mut hasher);
        }
    }
    hasher.finish()
}

#[derive(Clone, Copy, Default)]
struct AlignmentChoice {
    length: usize,
    first: Option<usize>,
    ambiguous: bool,
}

impl AlignmentChoice {
    fn best(self, alternative: Self) -> Self {
        match self.length.cmp(&alternative.length) {
            std::cmp::Ordering::Less => alternative,
            std::cmp::Ordering::Greater => self,
            std::cmp::Ordering::Equal => Self {
                ambiguous: self.ambiguous
                    || alternative.ambiguous
                    || self.first != alternative.first,
                ..self
            },
        }
    }
}

struct AlignedBlock {
    old: usize,
    new: usize,
    next: Option<usize>,
}

/// Count distinct optimal alignments, merging two paths that lead to the same matched blocks.
fn align(old: &[usize], new: &[usize]) -> Result<Vec<(usize, usize)>, WritebackError> {
    if old.len().saturating_mul(new.len()) > MAX_ALIGNMENT_CELLS {
        return Err(WritebackError::AmbiguousAlignment);
    }
    let mut below = vec![AlignmentChoice::default(); new.len() + 1];
    let mut row = below.clone();
    let mut matches = Vec::new();
    for (old_index, old_block) in old.iter().enumerate().rev() {
        for (new_index, new_block) in new.iter().enumerate().rev() {
            let mut choice = below[new_index].best(row[new_index + 1]);
            let tail = below[new_index + 1];
            if old_block == new_block && tail.length + 1 >= choice.length {
                let first = Some(matches.len());
                matches.push(AlignedBlock { old: old_index, new: new_index, next: tail.first });
                choice = choice.best(AlignmentChoice {
                    length: tail.length + 1,
                    first,
                    ambiguous: tail.ambiguous,
                });
            }
            row[new_index] = choice;
        }
        std::mem::swap(&mut below, &mut row);
    }
    let choice = below[0];
    if choice.ambiguous {
        return Err(WritebackError::AmbiguousAlignment);
    }
    let mut result = Vec::with_capacity(choice.length);
    let mut next = choice.first;
    while let Some(index) = next {
        let matched = &matches[index];
        result.push((matched.old, matched.new));
        next = matched.next;
    }
    Ok(result)
}

fn reject_moved_blocks(
    old: &[usize],
    new: &[usize],
    anchors: &[(usize, usize)],
) -> Result<(), WritebackError> {
    let (mut old_start, mut new_start) = (0, 0);
    let mut removed = HashSet::new();
    let mut inserted = HashSet::new();
    for (old_end, new_end) in anchors.iter().copied().chain(std::iter::once((old.len(), new.len())))
    {
        removed.extend(old[old_start..old_end].iter().copied());
        inserted.extend(new[new_start..new_end].iter().copied());
        old_start = old_end + 1;
        new_start = new_end + 1;
    }
    if !removed.is_disjoint(&inserted) {
        return Err(WritebackError::AmbiguousAlignment);
    }
    Ok(())
}
