use devworks_core::protocol::records::HelpPassage;
use eframe::egui::{self, Ui};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use std::{borrow::Cow, collections::HashMap};

#[derive(Default)]
pub(crate) struct HelpMarkdown {
    cache: CommonMarkCache,
    fences: HashMap<i64, (char, usize)>,
}

impl HelpMarkdown {
    pub(crate) fn clear(&mut self) {
        self.fences.clear();
    }

    fn source<'a>(&self, passage: &'a HelpPassage) -> Cow<'a, str> {
        let text = &passage.text.0;
        match self.fences.get(&passage.offset.get()) {
            Some((mark, count)) => {
                Cow::Owned(format!("{}\n{text}", mark.to_string().repeat(*count)))
            }
            None => Cow::Borrowed(text),
        }
    }

    pub(crate) fn observe(&mut self, passage: &HelpPassage) {
        if passage.has_more {
            let next = passage.offset.get() + passage.text.0.chars().count() as i64;
            if let Some(fence) = open_fence(&self.source(passage)) {
                self.fences.insert(next, fence);
            } else {
                self.fences.remove(&next);
            }
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, passage: &HelpPassage) -> Option<String> {
        let source = self.source(passage);
        let first = ui.ctx().output(|output| output.commands.len());
        CommonMarkViewer::new()
            .render_html_fn(Some(&|ui, html| {
                // Generated references keep their source maintenance markers in HTML comments.
                if !html.trim_start().starts_with("<!--") {
                    ui.label(html);
                }
            }))
            .show(ui, &mut self.cache, &source);

        // Dispatch bundled help: references through the local reader. Help can include add-on
        // content, so never pass a URL from the viewer to the operating system.
        let mut topic = None;
        ui.ctx().output_mut(|output| {
            let mut index = 0;
            output.commands.retain(|command| {
                let from_help = index >= first;
                index += 1;
                if from_help && let egui::OutputCommand::OpenUrl(link) = command {
                    topic = link
                        .url
                        .strip_prefix("help:")
                        .filter(|id| crate::frame::id(id).is_some())
                        .map(str::to_owned);
                    return false;
                }
                true
            });
        });
        topic
    }
}

fn open_fence(source: &str) -> Option<(char, usize)> {
    // A closed fence ends before its line break in the parser's source range. The extra
    // newline distinguishes a closing fence at the very end from a block cut by pagination.
    let source = format!("{source}\n");
    Parser::new(&source)
        .into_offset_iter()
        .find_map(|(event, span)| {
            if matches!(
                event,
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_)))
            ) && span.end == source.len()
            {
                let mark = source[span.start..].chars().next()?;
                let count = source[span.start..]
                    .chars()
                    .take_while(|c| *c == mark)
                    .count();
                return Some((mark, count));
            }
            None
        })
}
