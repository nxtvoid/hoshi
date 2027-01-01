//! Images of a Bitbucket pull request's comments an agent asks the user for, who pastes them
//! in a card. Each one is kept by its address, so nobody is asked for it again.

use crate::agent_repository::Moment;
use crate::attachments::MAX_BYTES;
use crate::comment_images::{self, DESCRIPTION, address_hash};
use crate::secret_requests::{Asked, Card, DEFAULT_WAIT, Waits, join, open, settle, wait_all};
use crate::{Engine, State, delegation, lock};
use hoshi_core::{
    Command, CommandError, CommentImage, ImageComment, ItemContent, RequestResponse, RequestStatus,
};
use hoshi_forge::PullRequestConversation;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Weak};
use std::time::{Duration, SystemTime};

/// The most images one card asks for.
const MAX_IMAGES: usize = 12;
const QUOTE_CHARS: usize = 280;
const EXTENSIONS: [&str; 4] = ["png", "jpg", "gif", "webp"];

const NOT_SEEN_NOTE: &str = "Go on without those in notSeen: don't ask for them again unless the user says to, and tell the user which comments you answered or worked on without seeing their image.";

/// An image the user pasted, for the slot of `id`.
pub struct PastedImage {
    pub id: String,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Whether any image a call asks for is in a comment, not in the description.
pub(crate) fn asks_for_comments(arguments: &Value) -> bool {
    let in_description = |id: &str| {
        id.strip_prefix(DESCRIPTION)
            .is_some_and(|rest| rest.starts_with('-'))
    };
    arguments["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|id| !in_description(id))
}

/// The images of a pull request's description and comments, with the comment each is in.
fn images_of(conversation: &PullRequestConversation) -> Vec<(ImageComment, Vec<CommentImage>)> {
    let described = std::iter::once((
        ImageComment {
            author: conversation.author.clone(),
            at: None,
            path: None,
            line: None,
            text: String::new(),
            url: conversation.url.clone(),
            images: Vec::new(),
        },
        DESCRIPTION,
        conversation.body.as_str(),
    ));
    let commented = conversation.review_threads.iter().flat_map(|thread| {
        thread.comments.iter().map(|comment| {
            (
                ImageComment {
                    author: comment.author.clone(),
                    at: Some(comment.created_at.clone()),
                    path: thread.path.clone(),
                    line: thread.line,
                    text: String::new(),
                    url: comment.url.clone(),
                    images: Vec::new(),
                },
                comment.id.as_str(),
                comment.body.as_str(),
            )
        })
    });
    described
        .chain(commented)
        .filter_map(|(comment, owner, body)| {
            let (marked, images) = comment_images::mark(owner, body);
            let text = quote(marked, &images);
            (!images.is_empty()).then_some((ImageComment { text, ..comment }, images))
        })
        .collect()
}

/// What a comment says besides its images, on one line.
fn quote(mut marked: String, images: &[CommentImage]) -> String {
    for image in images {
        marked = marked.replace(&format!("[image {}]", image.id), " ");
    }
    let text = marked.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(QUOTE_CHARS) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

/// The file of the image at `url`, once the user pasted it.
fn file_of(folder: &Path, url: &str) -> Option<PathBuf> {
    let stem = address_hash(url);
    EXTENSIONS
        .iter()
        .map(|extension| folder.join(format!("{stem}.{extension}")))
        .find(|path| path.is_file())
}

/// The file of the image at `url`, once the user pasted it, kept for another month.
fn kept(folder: &Path, url: &str) -> Option<PathBuf> {
    let path = file_of(folder, url)?;
    let _ = std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(SystemTime::now()));
    Some(path)
}

/// A pasted image on disk that agents don't get until it is published.
struct Unpublished {
    partial: PathBuf,
    stem: PathBuf,
    extension: &'static str,
}

impl Unpublished {
    /// Makes it the only image kept for its address, or fails.
    fn publish(&self) -> std::io::Result<()> {
        for other in EXTENSIONS.iter().filter(|other| **other != self.extension) {
            match std::fs::remove_file(self.stem.with_extension(other)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        std::fs::rename(&self.partial, self.stem.with_extension(self.extension))
    }

    fn withdraw(&self) {
        let _ = std::fs::remove_file(self.stem.with_extension(self.extension));
    }
}

/// Publishes all of `images`, or none, leaving the ones kept for those it didn't get to.
fn publish_all(images: &[Unpublished]) -> std::io::Result<()> {
    for (index, image) in images.iter().enumerate() {
        if let Err(error) = image.publish() {
            images[..index].iter().for_each(Unpublished::withdraw);
            return Err(error);
        }
    }
    Ok(())
}

impl Drop for Unpublished {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.partial);
    }
}

fn write(folder: &Path, url: &str, image: &PastedImage) -> Result<Unpublished, String> {
    let extension = match image.mime_type.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        other => return Err(format!("{other} is not an image agents read")),
    };
    if image.bytes.is_empty() || image.bytes.len() > MAX_BYTES {
        return Err(format!("image of {} bytes", image.bytes.len()));
    }
    let failed = |error: std::io::Error| error.to_string();
    std::fs::create_dir_all(folder).map_err(failed)?;
    let written = Unpublished {
        partial: folder.join(format!("{}.part", delegation::new_id())),
        stem: folder.join(address_hash(url)),
        extension,
    };
    std::fs::write(&written.partial, &image.bytes).map_err(failed)?;
    Ok(written)
}

pub(crate) fn image_waits(state: &mut State) -> &mut Waits<()> {
    &mut state.image_waits
}

/// The comments of `found` with an image of `ids`, with only those images.
fn comments_with(
    found: &[(ImageComment, Vec<CommentImage>)],
    ids: &HashSet<&str>,
) -> Vec<ImageComment> {
    found
        .iter()
        .filter_map(|(comment, images)| {
            let images: Vec<CommentImage> = images
                .iter()
                .filter(|image| ids.contains(image.id.as_str()))
                .cloned()
                .collect();
            (!images.is_empty()).then(|| ImageComment {
                images,
                ..comment.clone()
            })
        })
        .collect()
}

/// A card for images a call waits for, and the addresses of the images it asks for.
pub(crate) struct SharedCard {
    card: Card<()>,
    asks_for: HashSet<String>,
}

/// The cards for images open in the caller's thread, to learn how they end. They stay open no
/// longer for it.
pub(crate) fn cards_open_now(state: &mut State, caller: &str) -> Vec<SharedCard> {
    join_open_cards(state, caller, Duration::ZERO, |_| true)
}

/// Waits for the cards open in the caller's thread that ask for an image `wanted`, which stay
/// open for `wait` from now at least.
fn join_open_cards(
    state: &mut State,
    caller: &str,
    wait: Duration,
    wanted: impl Fn(&str) -> bool,
) -> Vec<SharedCard> {
    let State {
        model, image_waits, ..
    } = state;
    model
        .pending_requests(caller)
        .into_iter()
        .filter_map(|item| {
            let ItemContent::ImageRequest { comments, .. } = &item.content else {
                return None;
            };
            let asks_for: HashSet<String> = comments
                .iter()
                .flat_map(|comment| &comment.images)
                .map(|image| image.url.clone())
                .collect();
            if !asks_for.iter().any(|url| wanted(url)) {
                return None;
            }
            let card = join(image_waits, &item.id, wait)?;
            Some(SharedCard { card, asks_for })
        })
        .collect()
}

/// The cards among `shared` that ask for images of `missing`, which keeps the rest.
fn covering(
    shared: Vec<SharedCard>,
    urls: &HashMap<&str, &str>,
    missing: &mut HashSet<&str>,
) -> Vec<Card<()>> {
    shared
        .into_iter()
        .filter_map(|SharedCard { card, asks_for }| {
            let before = missing.len();
            missing.retain(|id| !asks_for.contains(urls[id]));
            (missing.len() < before).then_some(card)
        })
        .collect()
}

/// The `pull_request_images` tool: shows a card with a slot for each image not kept yet nor
/// asked for in a card, and waits for the user. `earlier` are the cards open when the agent
/// `asked`: what the user skipped in them since isn't asked for again. Nothing once the
/// conversation left that moment or the user stopped its turn.
pub(crate) fn request_images(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    asked: &Moment,
    earlier: Vec<SharedCard>,
    conversation: &PullRequestConversation,
    arguments: &Value,
) -> Result<Value, String> {
    let mut seen = HashSet::new();
    let wanted: Vec<&str> = arguments["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| seen.insert(*id))
        .collect();
    if wanted.is_empty() {
        return Err("pass `images`, the ids pull_request_read shows".into());
    }
    if wanted.len() > MAX_IMAGES {
        return Err(format!(
            "ask for at most {MAX_IMAGES} images: only the ones you can't do without"
        ));
    }
    let found = images_of(conversation);
    let urls: HashMap<&str, &str> = found
        .iter()
        .flat_map(|(_, images)| images)
        .map(|image| (image.id.as_str(), image.url.as_str()))
        .collect();
    if let Some(unknown) = wanted.iter().find(|id| !urls.contains_key(*id)) {
        return Err(format!(
            "there is no image {unknown} in #{}: pull_request_read shows the ids",
            conversation.number
        ));
    }
    let closing = "hoshi is closing";
    let folder = lock(&*weak.upgrade().ok_or(closing)?)
        .comment_images_dir
        .clone();
    for id in &wanted {
        // The sweep of old files must not take it while the user answers.
        kept(&folder, urls[id]);
    }
    let cards = {
        let shared = weak.upgrade().ok_or(closing)?;
        let mut state = lock(&shared);
        if !state.agent_goes_on(caller, asked) {
            return Err("the turn that asked for these images is over".into());
        }
        let mut seen = HashSet::new();
        let mut missing: HashSet<&str> = wanted
            .iter()
            .copied()
            .filter(|id| file_of(&folder, urls[id]).is_none() && seen.insert(urls[id]))
            .collect();
        let still_open = join_open_cards(&mut state, caller, DEFAULT_WAIT, |url| {
            missing.iter().any(|id| urls[id] == url)
        });
        let mut cards = covering(still_open, &urls, &mut missing);
        cards.extend(covering(earlier, &urls, &mut missing));
        let comments = comments_with(&found, &missing);
        if !comments.is_empty() {
            let content = ItemContent::ImageRequest {
                number: conversation.number,
                comments,
                status: RequestStatus::Pending,
                given: None,
            };
            cards.push(open(
                &mut state,
                caller,
                content,
                DEFAULT_WAIT,
                image_waits,
            )?);
        }
        cards
    };
    let endings = wait_all(&cards, weak, caller, image_waits)?;
    let status = if endings.iter().any(|how| matches!(how, Asked::Cancelled)) {
        "cancelled"
    } else if endings.iter().any(|how| matches!(how, Asked::TimedOut)) {
        "timed_out"
    } else {
        "answered"
    };
    let (mut images, mut not_seen) = (Vec::new(), Vec::new());
    for id in wanted {
        match kept(&folder, urls[id]) {
            Some(path) => images.push(json!({ "id": id, "path": path.to_string_lossy() })),
            None => not_seen.push(id),
        }
    }
    let mut answer = json!({ "status": status, "images": images });
    if !not_seen.is_empty() {
        answer["notSeen"] = json!(not_seen);
        answer["note"] = json!(NOT_SEEN_NOTE);
    }
    Ok(answer)
}

impl Engine {
    /// The user's answer to an image request: the images they pasted, none to go on without
    /// them. The images only reach files; the transcript records how many there were.
    pub fn answer_image_request(
        &self,
        thread_id: &str,
        request_id: &str,
        images: &[PastedImage],
    ) -> Result<(), CommandError> {
        let refused = || CommandError::RequestNotPending {
            request_id: request_id.to_owned(),
        };
        let (asked, folder) = {
            let state = lock(&self.state);
            let asked = state
                .model
                .pending_request(request_id)
                .filter(|item| item.thread_id == thread_id)
                .and_then(|item| match &item.content {
                    ItemContent::ImageRequest { comments, .. } => Some(comments.clone()),
                    _ => None,
                })
                .ok_or_else(refused)?;
            (asked, state.comment_images_dir.clone())
        };
        let written = asked
            .iter()
            .flat_map(|comment| &comment.images)
            .filter_map(|asked| {
                let image = images.iter().find(|image| image.id == asked.id)?;
                Some(write(&folder, &asked.url, image))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|detail| CommandError::Internal { detail })?;
        let mut state = lock(&self.state);
        if state.model.pending_request(request_id).is_none() {
            return Err(refused());
        }
        publish_all(&written).map_err(|error| CommandError::Internal {
            detail: error.to_string(),
        })?;
        let answered = state.run_command(Command::RequestRespond {
            answer_attachments: Vec::new(),
            thread_id: thread_id.to_owned(),
            request_id: request_id.to_owned(),
            response: RequestResponse::Images {
                given: written.len() as u32,
            },
        });
        if let Err(error) = answered {
            written.iter().for_each(Unpublished::withdraw);
            return Err(error);
        }
        settle(&mut state.image_waits, request_id, &Asked::Answered(()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(bytes: &[u8]) -> PastedImage {
        PastedImage {
            id: "41-1".into(),
            mime_type: "image/jpeg".into(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn a_failed_answer_keeps_the_images_it_did_not_get_to() {
        let folder = std::env::temp_dir().join(format!("hoshi-{}", delegation::new_id()));
        let [first, stuck, last] = ["1", "2", "3"]
            .map(|name| format!("https://bitbucket.org/acme/shop/images/{name}.png"));
        std::fs::create_dir_all(folder.join(format!("{}.png", address_hash(&stuck)))).unwrap();
        write(&folder, &last, &jpeg(b"older"))
            .unwrap()
            .publish()
            .unwrap();
        let answer =
            [&first, &stuck, &last].map(|url| write(&folder, url, &jpeg(b"newer")).unwrap());

        assert!(publish_all(&answer).is_err());

        assert_eq!(kept(&folder, &first), None);
        let path = kept(&folder, &last).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"older");
        drop(answer);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn an_image_is_not_published_beside_an_older_one_that_stays() {
        let folder = std::env::temp_dir().join(format!("hoshi-{}", delegation::new_id()));
        let url = "https://bitbucket.org/acme/shop/images/1.png";
        let undeletable = folder.join(format!("{}.png", address_hash(url)));
        std::fs::create_dir_all(&undeletable).unwrap();
        let jpeg = jpeg(b"jpeg");

        assert!(write(&folder, url, &jpeg).unwrap().publish().is_err());
        assert_eq!(kept(&folder, url), None);

        std::fs::remove_dir(&undeletable).unwrap();
        write(&folder, url, &jpeg).unwrap().publish().unwrap();
        let path = kept(&folder, url).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"jpeg");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
