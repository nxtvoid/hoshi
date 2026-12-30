//! Against a real Jira site, with an account and an issue given by the environment:
//! `HOSHI_JIRA_SITE`, `HOSHI_JIRA_LOGIN` (`email:token`) and `HOSHI_JIRA_PARENT`, an issue
//! with two subtasks or more, which end in the order they had.

use hoshi_core::IssueAction;
use hoshi_forge::{ForgeError, IssueTracker, Jira, JiraCredentials};

fn asked(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

#[test]
#[ignore = "changes a real Jira issue"]
fn subtasks_are_reordered_and_comments_read() {
    let login = asked("HOSHI_JIRA_LOGIN");
    let (email, token) = login.trim().split_once(':').expect("email:token");
    let credentials = JiraCredentials::new(&asked("HOSHI_JIRA_SITE"), email, token).unwrap();
    let credentials = Jira::connect(credentials).unwrap();
    println!("token with scopes: {}", credentials.cloud_id.is_some());
    let jira = Jira::new(move || Some(credentials.clone()));
    let parent = asked("HOSHI_JIRA_PARENT");
    let order = || {
        let detail = jira.issue(&parent)?;
        if detail.subtasks_unranked {
            return Err(ForgeError::Unexpected("the order couldn't be read".into()));
        }
        let keys = detail.subtasks.into_iter().map(|each| each.key);
        Ok::<Vec<String>, ForgeError>(keys.collect())
    };
    let rank = |subtasks: &[String]| {
        let subtasks = subtasks.to_vec();
        jira.act(&parent, &IssueAction::OrderSubtasks { subtasks })
    };

    let before = order().unwrap();
    assert!(before.len() > 1, "{parent} needs two subtasks: {before:?}");
    let reversed: Vec<String> = before.iter().rev().cloned().collect();
    let ranked = rank(&reversed);
    let after = order();
    rank(&before).unwrap();
    ranked.unwrap();
    let after = after.unwrap();
    println!("{before:?} -> {after:?} -> {:?}", order().unwrap());
    assert_eq!(after, reversed);
    assert_eq!(order().unwrap(), before);

    let (comments, older) = jira.comments(&parent, None).unwrap();
    println!("{} comments, {older} older", comments.len());
}
