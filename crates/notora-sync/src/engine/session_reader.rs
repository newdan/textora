use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

use crate::synology::{NoteDetail, NoteDisposition, NoteSummary, NotebookKind, Session};

use super::{Attachment, Detail, Disposition, Inventory, Listing, Reader};

pub struct SessionReader<'a> {
    session: &'a Session,
    active_detail: RefCell<Option<NoteDetail>>,
}

impl<'a> SessionReader<'a> {
    pub fn new(session: &'a Session) -> Self {
        Self { session, active_detail: RefCell::new(None) }
    }
}

impl Reader for SessionReader<'_> {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(self.inventory()?.listings)
    }

    fn inventory(&self) -> io::Result<Inventory> {
        let notebooks = self.session.notebooks().map_err(io::Error::other)?;
        let eligible = notebooks
            .iter()
            .filter(|notebook| notebook.kind == NotebookKind::Standard)
            .map(|notebook| notebook.object_id.as_str())
            .collect::<HashSet<_>>();
        let mut listings = Vec::new();
        let mut attachment_hints = HashMap::new();
        for (summary, hint) in
            self.session.notes_with_attachment_hints().map_err(io::Error::other)?
        {
            if summary.disposition != NoteDisposition::Recycled
                && !eligible.contains(summary.parent_id.as_str())
            {
                continue;
            }
            if let Some(hint) = hint {
                attachment_hints.insert(summary.object_id.clone(), hint);
            }
            listings.push(to_listing(summary));
        }
        Ok(Inventory { listings, notebooks: Some(notebooks), attachment_hints })
    }

    fn recycled_listing(&self, object_id: &str) -> io::Result<Option<Listing>> {
        Ok(self.session.recycled_summary(object_id).map_err(io::Error::other)?.map(to_listing))
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        let remote = self
            .session
            .note(&listing.object_id, &listing.notebook_id)
            .map_err(io::Error::other)?;
        let detail = Detail {
            listing: to_listing(remote.summary.clone()),
            html: remote.html.clone(),
            metadata: remote.raw.clone(),
            attachments: remote.attachments.iter().cloned().map(Attachment::from).collect(),
        };
        self.active_detail.replace(Some(remote));
        Ok(detail)
    }

    fn download(
        &self,
        note: &Detail,
        attachment: &Attachment,
        mut destination: &mut dyn Write,
    ) -> io::Result<()> {
        let active = self.active_detail.borrow();
        let remote = active
            .as_ref()
            .filter(|remote| to_listing(remote.summary.clone()) == note.listing)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "附件详情已失效"))?;
        let attachment = remote
            .attachments
            .iter()
            .find(|candidate| {
                candidate.file_id == attachment.file_id
                    && candidate.reference == attachment.reference
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "附件不属于当前笔记版本"))?;
        self.session
            .download_attachment(remote, attachment, &mut destination)
            .map_err(io::Error::other)?;
        Ok(())
    }
}

fn to_listing(summary: NoteSummary) -> Listing {
    Listing {
        object_id: summary.object_id,
        notebook_id: summary.parent_id,
        version: summary.version,
        title: summary.title,
        disposition: match summary.disposition {
            NoteDisposition::Active => Disposition::Active,
            NoteDisposition::Encrypted => Disposition::Encrypted,
            NoteDisposition::Recycled => Disposition::Recycled,
        },
    }
}
