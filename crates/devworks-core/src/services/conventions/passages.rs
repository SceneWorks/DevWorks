//! Bounded UTF-8 and binary source reads, performed outside SQL with actual reader leases.
use super::{ConventionService, access, model, queries};
use crate::{
    context::InvocationContext,
    ports::{Preparation, storage::*},
    protocol::{
        DomainErrorCode,
        data::DataScope,
        records::*,
        support::{BoundedText, GraphText},
    },
    services::{
        artifacts::ConventionSourceSelection,
        cursor::CursorBinding,
        evals::{
            adoption::knowledge,
            applicability::{self, Treatment},
        },
        kernel::{Failure, Refusal, counter},
    },
};
use base64::Engine;

pub(super) struct DocumentRequest<'a> {
    pub owner: StoredConvention,
    pub exact_revision: bool,
    pub scope: Option<&'a DataScope>,
    pub format: ConventionFormat,
    pub resource: Option<StoredConventionResource>,
    pub cursor: Option<&'a str>,
    pub max_chars: usize,
    pub max_bytes: usize,
    pub intent: serde_json::Value,
}
pub(super) struct PreparedDocument {
    pub scoped_generation: Option<usize>,
    pub owner: StoredConvention,
    pub resource: Option<StoredConventionResource>,
    pub scope_revision: i64,
    pub format: ConventionFormat,
    pub passage: Option<ConventionPassage>,
    pub binary: Option<ConventionBinaryPassage>,
    pub reason: Option<String>,
}
fn invalid(error: impl std::fmt::Display) -> StorageError {
    StorageError::InvalidRecord(error.to_string())
}
fn unavailable() -> Failure {
    Refusal::new(DomainErrorCode::SourceChanged, "convention_source", None).into()
}
/// Access to the exact owner and its Markdown source is checked by the passage reader.
fn scoped_markdown(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    owner: &StoredConvention,
) -> Result<Option<(usize, String)>, StorageError> {
    let Some(project) = ctx.project_id().filter(|_| ctx.assignment_id().is_some()) else {
        return Ok(None);
    };
    if owner.lifecycle != "Active"
        || !applicability::has_decisions(read.evals(), project, &owner.id)?
        || read
            .conventions()
            .convention(&owner.id, None, std::slice::from_ref(&owner.scope))?
            .as_ref()
            != Some(owner)
    {
        return Ok(None);
    }
    let Some(d) = applicability::assignment_decision(read, ctx, None)? else {
        return Ok(None);
    };
    let baseline = knowledge::delivery_binding(
        &owner.id,
        &knowledge::convention_revision(read.conventions(), owner)?,
    )?;
    Ok(
        match applicability::matched_approval(
            read,
            &owner.id,
            &d.context,
            &d.connection,
            &baseline,
        )? {
            Some((generation, a)) => match a.treatment {
                Treatment::Text(text) => Some((generation, text)),
                _ => None,
            },
            None => None,
        },
    )
}

impl ConventionService {
    pub(super) fn prepare_document(
        &self,
        ctx: &InvocationContext,
        env: &Preparation<'_>,
        request: DocumentRequest<'_>,
    ) -> Result<PreparedDocument, Failure> {
        if matches!(
            request.format,
            ConventionFormat::Manifest | ConventionFormat::SectionPath
        ) {
            return Err(Refusal::new(
                DomainErrorCode::UnsupportedCapability,
                "convention_format",
                None,
            )
            .into());
        }
        if self.is_stopped() || env.stopped(self.clock.now_ms().get()) {
            return Err(StorageError::Cancelled.into());
        }
        let (revision, lease, scoped_text) = env.read(|read| {
            Ok((|| {
                let scoped = access::scope(read, ctx, request.scope, false)?;
                let revision = queries::scope_revision(read, &scoped.readable)?;
                let selection = match request.format {
                    ConventionFormat::Raw => ConventionSourceSelection::Raw,
                    ConventionFormat::Resource => ConventionSourceSelection::Resource(
                        request.resource.as_ref().ok_or_else(unavailable)?,
                    ),
                    _ => ConventionSourceSelection::Markdown,
                };
                let absent = match request.format {
                    ConventionFormat::Raw => request.owner.raw_content_ref.is_none(),
                    _ => request.owner.content_ref.is_none(),
                };
                let lease = if absent || request.owner.lifecycle == "Deleted" {
                    None
                } else {
                    Some(self.artifacts.resolve_convention_source(
                        read,
                        ctx,
                        request.scope,
                        &request.owner,
                        selection,
                    )?)
                };
                let scoped_text = if lease.is_some()
                    && !request.exact_revision
                    && matches!(request.format, ConventionFormat::Markdown)
                {
                    scoped_markdown(read, ctx, &request.owner)?
                } else {
                    None
                };
                Ok::<_, Failure>((revision, lease, scoped_text))
            })())
        })??;
        let mut prepared = PreparedDocument {
            scoped_generation: scoped_text.as_ref().map(|(generation, _)| *generation),
            owner: request.owner,
            resource: request.resource,
            scope_revision: revision,
            format: request.format,
            passage: None,
            binary: None,
            reason: None,
        };
        let Some(lease) = lease else {
            prepared.reason = Some(
                "This recorded revision has no available source for the selected format.".into(),
            );
            return Ok(prepared);
        };
        let source_revision = prepared.owner.revision.to_string();
        let intent = serde_json::to_string(&request.intent).map_err(invalid)?;
        let mut parts = vec![intent.as_str(), source_revision.as_str()];
        let generation = prepared.scoped_generation.map(|g| format!("scoped-{g}"));
        if let Some(g) = &generation {
            parts.push(g);
        }
        let cursor = CursorBinding::new(ctx, "conventions.source", &parts, revision);
        let position = request.cursor.map(|c| cursor.decode(c)).transpose()?;
        if matches!(prepared.format, ConventionFormat::Resource) {
            let offset = position
                .as_deref()
                .map(|s| s.parse::<u64>().map_err(|_| StorageError::CursorExpired))
                .transpose()?
                .unwrap_or(0);
            if offset > lease.version.byte_count as u64 {
                return Err(StorageError::CursorExpired.into());
            }
            let mut bytes = lease
                .read_range_controlled(offset, request.max_bytes + 1, &mut || {
                    self.is_stopped() || env.stopped(self.clock.now_ms().get())
                })
                .map_err(source_error)?;
            let more = bytes.len() > request.max_bytes;
            bytes.truncate(request.max_bytes);
            let end = offset
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| invalid("resource offset overflow"))?;
            prepared.binary = Some(ConventionBinaryPassage {
                base64: BoundedText(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                first_byte: counter(i64::try_from(offset).map_err(invalid)?),
                byte_length: counter(bytes.len() as i64),
                next_cursor: more.then(|| BoundedText(cursor.encode(&end.to_string()))),
                has_more: more,
            });
        } else {
            let (chars, offset) = position
                .as_deref()
                .map(|s| {
                    s.split_once(':')
                        .ok_or(StorageError::CursorExpired)
                        .and_then(|(a, b)| {
                            Ok((
                                a.parse::<u64>().map_err(|_| StorageError::CursorExpired)?,
                                b.parse::<u64>().map_err(|_| StorageError::CursorExpired)?,
                            ))
                        })
                })
                .transpose()?
                .unwrap_or((0, 0));
            let size = scoped_text
                .as_ref()
                .map_or(lease.version.byte_count as u64, |(_, text)| {
                    text.len() as u64
                });
            if offset > size {
                return Err(StorageError::CursorExpired.into());
            }
            // Check that the approved source remains readable, even on the treatment branch.
            let mut stopped = || self.is_stopped() || env.stopped(self.clock.now_ms().get());
            let bytes = if let Some((_, text)) = scoped_text {
                lease
                    .read_range_controlled(0, 1, &mut stopped)
                    .map_err(source_error)?;
                let start = offset as usize;
                text.as_bytes()[start..text.len().min(start.saturating_add(65540))].to_vec()
            } else {
                lease
                    .read_range_controlled(offset, 65540, &mut stopped)
                    .map_err(source_error)?
            };
            let valid = match std::str::from_utf8(&bytes) {
                Ok(s) => s,
                Err(e) if e.error_len().is_none() && offset + (bytes.len() as u64) < size => {
                    std::str::from_utf8(&bytes[..e.valid_up_to()]).map_err(invalid)?
                }
                Err(e) => return Err(invalid(e).into()),
            };
            let mut count = 0_u64;
            let mut end = 0;
            for (byte, ch) in valid.char_indices() {
                if count >= request.max_chars as u64 || byte + ch.len_utf8() > 65536 {
                    break;
                }
                count += 1;
                end = byte + ch.len_utf8();
            }
            let next_byte = offset + end as u64;
            let next_char = chars
                .checked_add(count)
                .ok_or_else(|| invalid("source offset overflow"))?;
            let more = next_byte < size;
            prepared.passage = Some(ConventionPassage {
                text: GraphText(valid[..end].to_owned()),
                offset: counter(i64::try_from(chars).map_err(invalid)?),
                next_cursor: more
                    .then(|| BoundedText(cursor.encode(&format!("{next_char}:{next_byte}")))),
                has_more: more,
            });
        }
        Ok(prepared)
    }
    pub(super) fn publish_document(
        &self,
        read: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        scope: Option<&DataScope>,
        prepared: &PreparedDocument,
    ) -> Result<ConventionReadOutcome, Failure> {
        let scoped = access::scope(read, ctx, scope, false)?;
        if queries::scope_revision(read, &scoped.readable)? != prepared.scope_revision {
            return Err(StorageError::CursorExpired.into());
        }
        let owner = access::owner(
            read,
            ctx,
            &prepared.owner.id,
            Some(prepared.owner.revision),
            scope,
        )?;
        if owner != prepared.owner {
            return Err(unavailable());
        }
        if prepared.reason.is_none() {
            let selection = match prepared.format {
                ConventionFormat::Raw => ConventionSourceSelection::Raw,
                ConventionFormat::Resource => ConventionSourceSelection::Resource(
                    prepared.resource.as_ref().ok_or_else(unavailable)?,
                ),
                _ => ConventionSourceSelection::Markdown,
            };
            let _lease = self
                .artifacts
                .resolve_convention_source(read, ctx, scope, &owner, selection)?;
        }
        if let Some(expected) = prepared.scoped_generation
            && scoped_markdown(read, ctx, &owner)?.map(|(generation, _)| generation)
                != Some(expected)
        {
            return Err(StorageError::CursorExpired.into());
        }
        let record = model::record(&owner, self.index.status(read, &owner)?)?;
        if let Some(resource) = prepared.resource.as_ref() {
            if read
                .conventions()
                .convention_resource(
                    &owner.id,
                    &resource.id,
                    Some(owner.revision),
                    &scoped.readable,
                )?
                .as_ref()
                != Some(resource)
            {
                return Err(unavailable());
            }
            return Ok(ConventionReadOutcome::Resource {
                convention: record,
                resource: model::resource(resource, &owner)?,
                passage: prepared.binary.clone().ok_or_else(unavailable)?,
            });
        }
        Ok(ConventionReadOutcome::Document {
            view: ConventionReadView {
                convention: record,
                format: prepared.format.clone(),
                passage: prepared.passage.clone(),
                availability: if prepared.reason.is_some() {
                    ConventionAvailability::Unavailable
                } else {
                    ConventionAvailability::Available
                },
                reason: prepared
                    .reason
                    .clone()
                    .or_else(|| prepared.scoped_generation.map(super::scoped_passage_reason))
                    .map(BoundedText),
                manifest_schema: model::manifest_schema(),
            },
        })
    }
}
pub(super) fn source_error(
    error: crate::services::artifacts::lifecycle::ExactReadRefusal,
) -> Failure {
    match error {
        crate::services::artifacts::lifecycle::ExactReadRefusal::Storage(e) => Failure::Storage(e),
        _ => unavailable(),
    }
}
