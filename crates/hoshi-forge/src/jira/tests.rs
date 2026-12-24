use super::*;
use crate::fake::FakeApi;
use hoshi_core::IssueStage;

const ISSUE: &str = r#"{"key":"SHOP-142","fields":{
    "summary":"Login loops","updated":"2026-11-07T10:00:00.000+0000",
    "status":{"name":"Doing","statusCategory":{"key":"indeterminate"}},
    "issuetype":{"name":"Bug"},"priority":{"name":"High"},
    "project":{"projectTypeKey":"service_desk"},
    "assignee":{"accountId":"a1","displayName":"Ana Lee"},
    "reporter":null,"labels":["web"],
    "parent":{"key":"SHOP-90","fields":{"summary":"Sessions"}},
    "attachment":[{"id":"7","filename":"shot 1.png","mimeType":"image/png","size":9}],
    "description":{"type":"doc","content":[
        {"type":"paragraph","content":[{"type":"text","text":"It loops."}]}]},
    "customfield_10020":[{"name":"Sprint 11","state":"closed"},{"name":"Sprint 12","state":"active"}]
  },"transitions":[{"id":"31","name":"Finish","to":{"name":"Done","statusCategory":{"key":"done"}}}]}"#;

fn wrote(api: &FakeApi, request: &str) -> Value {
    let requests = api.requests();
    let (_, body) = requests
        .iter()
        .rev()
        .find(|(asked, _)| asked == request)
        .unwrap_or_else(|| panic!("no {request} in {requests:?}"));
    serde_json::from_str(body).unwrap()
}

#[test]
fn a_site_is_a_host_over_https_and_nothing_else() {
    assert_eq!(site_host("acme").as_deref(), Some("acme.atlassian.net"));
    assert_eq!(
        site_host(" https://Acme.atlassian.net/jira/your-work ").as_deref(),
        Some("acme.atlassian.net")
    );
    for refused in [
        "",
        "http://acme.atlassian.net",
        "https://ana@evil.example",
        "acme.atlassian.net:8080",
        "127.0.0.1",
        "a..b",
        "ac me",
    ] {
        assert_eq!(site_host(refused), None, "{refused}");
    }
}

#[test]
fn an_issue_is_known_by_its_pages() {
    let found = |url: &str| parse_issue_url(url).map(|(_, key)| key);
    let site = "https://acme.atlassian.net";
    for page in [
        "/browse/SHOP-142",
        "/browse/SHOP-142?focusedCommentId=1",
        "/jira/software/projects/SHOP/issues/SHOP-142",
        "/jira/software/c/projects/SHOP/boards/1?selectedIssue=SHOP-142",
    ] {
        let key = found(&format!("{site}{page}"));
        assert_eq!(key.as_deref(), Some("SHOP-142"), "{page}");
    }
    assert_eq!(found("https://acme.atlassian.net/browse/SHOP"), None);
    assert_eq!(found("acme.atlassian.net/browse/SHOP-1"), None);
    assert_eq!(found("https://github.com/acme/shop/issues/12"), None);
}

#[test]
fn credentials_come_back_whole_and_never_print_the_token() {
    let mut credentials = JiraCredentials::new("acme", "ana@example.com", " secret ").unwrap();
    credentials.cloud_id = Some("c-1".into());
    credentials.name = "Ana Lee".into();
    assert_eq!(
        JiraCredentials::decode(&credentials.encode()),
        Some(credentials.clone())
    );
    assert!(!format!("{credentials:?}").contains("secret"));
    assert_eq!(
        JiraCredentials::new("acme", "ana@example.com", "a\nb"),
        None
    );
}

#[test]
fn an_issue_reads_with_its_sprint_moves_and_latest_comments_in_order() {
    let api = FakeApi::start([
        (
            "GET /rest/api/3/field",
            200,
            r#"[{"id":"summary"},{"id":"customfield_10020","schema":{"custom":"com.pyxis.greenhopper.jira:gh-sprint"}}]"#,
        ),
        (
            "GET /rest/api/3/issue/SHOP-142?fields=summary,status,issuetype,priority,project,assignee,updated,reporter,labels,parent,attachment,description,customfield_10020&expand=transitions",
            200,
            ISSUE,
        ),
        (
            "GET /rest/api/3/issue/SHOP-142/comment?orderBy=-created&maxResults=50",
            200,
            r#"{"total":5,"comments":[
                {"id":"2","created":"2026-11-07T12:00:00.000+0000","jsdPublic":false,"author":null,"body":null},
                {"id":"1","created":"2026-11-07T11:00:00.000+0000","jsdPublic":true,"author":null,"body":null}]}"#,
        ),
        (
            "GET /rest/api/3/mypermissions?issueKey=SHOP-142&permissions=ADD_COMMENTS,EDIT_ISSUES,ASSIGN_ISSUES",
            200,
            r#"{"permissions":{"ADD_COMMENTS":{"havePermission":true},"EDIT_ISSUES":{"havePermission":false}}}"#,
        ),
    ]);

    let detail = api.jira().issue("SHOP-142").unwrap();

    assert_eq!(
        detail.issue.url,
        "https://acme.atlassian.net/browse/SHOP-142"
    );
    assert_eq!(detail.issue.status.stage, IssueStage::InProgress);
    assert_eq!(detail.issue.updated_at, "2026-11-07T10:00:00.000+00:00");
    assert_eq!(detail.sprint.as_deref(), Some("Sprint 12"));
    assert_eq!(detail.parent.unwrap().title, "Sessions");
    assert_eq!(detail.moves[0].to.stage, IssueStage::Done);
    assert_eq!(detail.description, "It loops.");
    let order: Vec<(&str, bool)> = detail
        .comments
        .iter()
        .map(|comment| (comment.id.as_str(), comment.internal))
        .collect();
    assert_eq!(order, [("1", false), ("2", true)]);
    assert_eq!(detail.older_comments, 3);
    assert!(detail.allowed.comment && !detail.allowed.edit && !detail.allowed.assign);
}

#[test]
fn a_comment_reaches_the_customer_only_when_asked() {
    let api = FakeApi::start([
        (
            "GET /rest/api/3/issue/SHOP-142?fields=summary,status,issuetype,priority,project,assignee,updated",
            200,
            ISSUE,
        ),
        ("POST /rest/api/3/issue/SHOP-142/comment", 201, "{}"),
    ]);
    let jira = api.jira();
    let comment = |to_customer| IssueAction::Comment {
        body: "On it".into(),
        to_customer,
    };
    let sent = "POST /rest/api/3/issue/SHOP-142/comment";

    jira.act("SHOP-142", &comment(false)).unwrap();
    assert_eq!(
        wrote(&api, sent)["properties"][0]["value"]["internal"],
        true
    );
    jira.act("SHOP-142", &comment(true)).unwrap();
    assert_eq!(wrote(&api, sent)["properties"], Value::Null);
}

#[test]
fn a_description_markdown_cannot_hold_is_never_written_over() {
    let api = FakeApi::start([
        (
            "GET /rest/api/3/issue/SHOP-142?fields=description",
            200,
            r#"{"fields":{"description":{"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"mention","attrs":{"text":"@Ana"}}]}]}}}"#,
        ),
        ("PUT /rest/api/3/issue/SHOP-142", 204, ""),
    ]);
    let jira = api.jira();
    let edit = |title: Option<&str>, description: Option<&str>| IssueAction::Edit {
        title: title.map(str::to_owned),
        description: description.map(str::to_owned),
    };

    let refused = jira.act("SHOP-142", &edit(None, Some("New")));
    assert!(matches!(refused, Err(ForgeError::Rejected(_))));
    jira.act("SHOP-142", &edit(Some("Title"), None)).unwrap();
    assert_eq!(
        wrote(&api, "PUT /rest/api/3/issue/SHOP-142"),
        json!({ "fields": { "summary": "Title" } })
    );
}

#[test]
fn a_search_goes_by_key_by_words_or_to_the_accounts_own_issues() {
    let api = FakeApi::start([
        (
            "GET /rest/api/3/issue/SHOP-142?fields=summary,status,issuetype,priority,project,assignee,updated",
            200,
            ISSUE,
        ),
        ("POST /rest/api/3/search/jql", 200, r#"{"issues":[]}"#),
    ]);
    let jira = api.jira();
    let sent = "POST /rest/api/3/search/jql";

    assert_eq!(jira.search("shop-142").unwrap().len(), 1);
    let page = "https://acme.atlassian.net/browse/SHOP-142";
    assert_eq!(jira.search(page).unwrap()[0].key, "SHOP-142");
    let other = "https://other.atlassian.net/browse/SHOP-142";
    assert_eq!(jira.search(other), Ok(Vec::new()));
    assert_eq!(jira.search("SHOP-9"), Ok(Vec::new()), "no such issue");
    jira.search("log\" OR 1").unwrap();
    assert_eq!(
        wrote(&api, sent)["jql"],
        r#"summary ~ "log*" AND summary ~ "OR*" AND summary ~ "1*" AND statusCategory != Done ORDER BY updated DESC"#
    );
    jira.search(" ").unwrap();
    let own = wrote(&api, sent)["jql"].to_string();
    assert!(own.contains("currentUser()"), "{own}");
}

#[test]
fn an_issue_is_created_as_the_kind_asked_or_told_which_there_are() {
    let api = FakeApi::start([
        (
            "GET /rest/api/3/issue/createmeta/SHOP/issuetypes?maxResults=100",
            200,
            r#"{"issueTypes":[{"id":"1","name":"Task"},{"id":"2","name":"Bug"},{"id":"3","name":"Sub-task","subtask":true}]}"#,
        ),
        ("POST /rest/api/3/issue", 201, r#"{"key":"SHOP-143"}"#),
    ]);
    let jira = api.jira();
    let create = |kind: Option<&str>, parent: Option<&str>| {
        jira.create(&NewIssue {
            project: "shop".into(),
            kind: kind.map(str::to_owned),
            title: "Crash".into(),
            description: String::new(),
            parent: parent.map(str::to_owned),
        })
    };
    let kind = || wrote(&api, "POST /rest/api/3/issue")["fields"]["issuetype"]["id"].clone();

    let (key, url) = create(Some("bug"), None).unwrap();
    assert_eq!(key, "SHOP-143");
    assert_eq!(url, "https://acme.atlassian.net/browse/SHOP-143");
    assert_eq!(kind(), "2");
    create(None, None).unwrap();
    assert_eq!(kind(), "1");
    create(None, Some("SHOP-90")).unwrap();
    assert_eq!(kind(), "3");
    let Err(ForgeError::Rejected(said)) = create(Some("Epic"), None) else {
        panic!("created an unknown kind");
    };
    assert!(said.contains("Task, Bug, Sub-task"));
}

#[test]
fn a_refusal_says_what_jira_said() {
    let text = r#"{"errorMessages":["Not here"],"errors":{"summary":"Too long"}}"#;
    assert_eq!(said(text, 400), "Not here; summary: Too long");
    assert_eq!(said("<html>", 502), "HTTP 502");
}

#[test]
fn pictures_point_at_their_files_or_keep_their_names() {
    let shot = IssueAttachment {
        id: "7".into(),
        name: "shot 1.png".into(),
        mime_type: "image/png".into(),
        bytes: 9,
    };
    let text = "See ![shot 1.png](jira-attachment:shot%201.png) and ![gone.png](jira-attachment:gone.png).";
    assert_eq!(
        place_pictures(text, &[shot], |each| Some(format!("/tmp/{}.png", each.id))),
        "See ![shot 1.png](/tmp/7.png) and _gone.png_."
    );
}

#[test]
fn links_written_like_a_picture_stay_and_hide_none() {
    let shot = IssueAttachment {
        id: "7".into(),
        name: "a.png".into(),
        mime_type: "image/png".into(),
        bytes: 9,
    };
    let text =
        "![b](https://acme.example/b.png) [x](jira-attachment:y) ![a.png](jira-attachment:a.png)";
    assert_eq!(
        place_pictures(text, &[shot], |_| Some("/tmp/7.png".into())),
        "![b](https://acme.example/b.png) [x](jira-attachment:y) ![a.png](/tmp/7.png)"
    );
}
