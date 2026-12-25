//! Images of a Bitbucket pull request's comments an agent asks the user for, who pastes them
//! in a card. Each one is kept by its address, so nobody is asked for it again.

use crate::attachments::MAX_BYTES;
use crate::comment_images::{self, address_hash};
use crate::secret_requests::{Asked, DEFAULT_WAIT, ask};
use crate::{Engine, State, delegation, lock};
use hoshi_core::{
    Command, CommandError, CommentImage, ImageComment, ItemContent, PullRequest, PullRequestDetail,
    RequestResponse, RequestStatus,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Weak};
use std::time::SystemTime;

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

/// The images of a pull request's description and comments, with the comment each is in.
fn images_of(
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
) -> Vec<(ImageComment, Vec<CommentImage>)> {
    let described = std::iter::once((
        ImageComment {
            author: pull_request.author.clone(),
            at: None,
            path: None,
            line: None,
            text: String::new(),
            url: pull_request.url.clone(),
            images: Vec::new(),
        },
        "description",
        detail.body.as_str(),
    ));
    let commented = detail.review_threads.iter().flat_map(|thread| {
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

/// The file of the image at `url`, once the user pasted it, kept for another month.
fn kept(folder: &Path, url: &str) -> Option<PathBuf> {
    let stem = address_hash(url);
    let path = EXTENSIONS
        .iter()
        .map(|extension| folder.join(format!("{stem}.{extension}")))
        .find(|path| path.is_file())?;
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

/// The `pull_request_images` tool: shows a card with a slot for each image not kept yet and
/// waits for the user.
pub(crate) fn request_images(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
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
    let found = images_of(pull_request, detail);
    let urls: HashMap<&str, &str> = found
        .iter()
        .flat_map(|(_, images)| images)
        .map(|image| (image.id.as_str(), image.url.as_str()))
        .collect();
    if let Some(unknown) = wanted.iter().find(|id| !urls.contains_key(*id)) {
        return Err(format!(
            "there is no image {unknown} in #{}: pull_request_read shows the ids",
            pull_request.number
        ));
    }
    let folder = {
        let shared = weak.upgrade().ok_or("hoshi is closing")?;
        lock(&shared).comment_images_dir.clone()
    };
    let mut asked = HashSet::new();
    let missing: HashSet<&str> = wanted
        .iter()
        .copied()
        .filter(|id| kept(&folder, urls[id]).is_none() && asked.insert(urls[id]))
        .collect();
    let comments: Vec<ImageComment> = found
        .iter()
        .filter_map(|(comment, images)| {
            let images: Vec<CommentImage> = images
                .iter()
                .filter(|image| missing.contains(image.id.as_str()))
                .cloned()
                .collect();
            (!images.is_empty()).then(|| ImageComment {
                images,
                ..comment.clone()
            })
        })
        .collect();
    let status = if comments.is_empty() {
        "answered"
    } else {
        let content = ItemContent::ImageRequest {
            number: pull_request.number,
            comments,
            status: RequestStatus::Pending,
            given: None,
        };
        match ask(weak, caller, content, DEFAULT_WAIT, |state| {
            &mut state.image_waits
        })? {
            Asked::Answered(()) => "answered",
            Asked::Cancelled => "cancelled",
            Asked::TimedOut => "timed_out",
        }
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
        if let Some(waiter) = state.image_waits.remove(request_id) {
            let _ = waiter.send(());
        }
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
