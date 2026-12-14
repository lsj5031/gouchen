//! The `[telegram]` section must be complete or the bot does not start.

use gc::config;
use std::path::PathBuf;

fn write_config(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gc-telegram-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sources.yaml");
    std::fs::write(&path, body).unwrap();
    path
}

fn message(path: &std::path::Path) -> String {
    match config::load_telegram(path) {
        Ok(_) => panic!("this config must not load"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_missing_telegram_section_is_a_clear_error() {
    let path = write_config("missing-section", "corpus_dir: ~/.local/share/corpus\n");
    let text = message(&path);
    assert!(text.contains("telegram"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_missing_token_is_a_clear_error() {
    let path = write_config("missing-token", "telegram:\n  allowed_chat_ids: [123]\n");
    let text = message(&path);
    assert!(text.contains("telegram.token"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn an_empty_token_is_a_clear_error() {
    let path = write_config(
        "empty-token",
        "telegram:\n  token: \"  \"\n  allowed_chat_ids: [123]\n",
    );
    let text = message(&path);
    assert!(text.contains("telegram.token"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_missing_chat_list_is_a_clear_error() {
    let path = write_config("missing-chats", "telegram:\n  token: \"1:abc\"\n");
    let text = message(&path);
    assert!(text.contains("allowed_chat_ids"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn an_empty_chat_list_is_a_clear_error() {
    let path = write_config(
        "empty-chats",
        "telegram:\n  token: \"1:abc\"\n  allowed_chat_ids: []\n",
    );
    let text = message(&path);
    assert!(text.contains("allowed_chat_ids"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_complete_section_loads_with_the_defaults() {
    let path = write_config(
        "complete",
        "corpus_dir: ~/.local/share/corpus\ntelegram:\n  token: \"1:abc\"\n  allowed_chat_ids: [123, -456]\n",
    );
    let telegram = config::load_telegram(&path).unwrap();
    assert_eq!(telegram.token, "1:abc");
    assert_eq!(telegram.allowed_chat_ids, vec![123, -456]);
    assert_eq!(telegram.embedding_url, config::DEFAULT_EMBEDDING_URL);
    assert_eq!(telegram.embedding_model, config::DEFAULT_EMBEDDING_MODEL);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn the_api_url_defaults_to_the_public_api() {
    let path = write_config(
        "api-default",
        "telegram:\n  token: \"1:abc\"\n  allowed_chat_ids: [123]\n",
    );
    let telegram = config::load_telegram(&path).unwrap();
    assert_eq!(telegram.api_url, config::DEFAULT_API_URL);
    assert!(!telegram.is_local_api());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_local_api_url_is_used_as_it_is() {
    let path = write_config(
        "api-local",
        "telegram:\n  token: \"1:abc\"\n  allowed_chat_ids: [123]\n  \
         api_url: http://127.0.0.1:8081/\n",
    );
    let telegram = config::load_telegram(&path).unwrap();
    assert_eq!(telegram.api_url, "http://127.0.0.1:8081");
    assert!(telegram.is_local_api());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn an_api_url_without_a_scheme_fails_at_startup() {
    let path = write_config(
        "api-no-scheme",
        "telegram:\n  token: \"1:abc\"\n  allowed_chat_ids: [123]\n  \
         api_url: 127.0.0.1:8081\n",
    );
    let text = message(&path);
    assert!(text.contains("telegram.api_url"), "{text}");
    assert!(text.contains("scheme"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn plain_http_on_a_public_host_fails_at_startup() {
    let path = write_config(
        "api-plain-http",
        "telegram:\n  token: \"1:abc\"\n  allowed_chat_ids: [123]\n  \
         api_url: http://api.example.com\n",
    );
    let text = message(&path);
    assert!(text.contains("telegram.api_url"), "{text}");
    assert!(text.contains("http"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn the_file_cap_follows_the_api() {
    let public = write_config(
        "cap-public",
        "corpus_dir: /tmp/gc-telegram-cap\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\n",
    );
    let inbox = config::load_inbox(&public).unwrap();
    assert_eq!(
        inbox.max_file_bytes,
        config::PUBLIC_API_MAX_FILE_MB * 1024 * 1024
    );

    let local = write_config(
        "cap-local",
        "corpus_dir: /tmp/gc-telegram-cap\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\n  api_url: http://127.0.0.1:8081\n",
    );
    let inbox = config::load_inbox(&local).unwrap();
    assert_eq!(
        inbox.max_file_bytes,
        config::LOCAL_API_MAX_FILE_MB * 1024 * 1024
    );
    let _ = std::fs::remove_dir_all(public.parent().unwrap());
    let _ = std::fs::remove_dir_all(local.parent().unwrap());
}

#[test]
fn a_cap_too_large_for_the_public_api_fails_at_startup() {
    let path = write_config(
        "cap-too-big",
        "corpus_dir: /tmp/gc-telegram-cap\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\ninbox:\n  max_file_mb: 500\n",
    );
    match config::load_inbox(&path) {
        Ok(_) => panic!("the public API cannot serve 500 MB, so this must fail"),
        Err(e) => {
            let text = e.to_string();
            assert!(text.contains("inbox.max_file_mb"), "{text}");
            assert!(text.contains("20"), "{text}");
        }
    }
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_local_api_may_raise_the_cap() {
    let path = write_config(
        "cap-local-big",
        "corpus_dir: /tmp/gc-telegram-cap\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\n  api_url: http://127.0.0.1:8081\n\
         inbox:\n  max_file_mb: 500\n",
    );
    let inbox = config::load_inbox(&path).unwrap();
    assert_eq!(inbox.max_file_bytes, 500 * 1024 * 1024);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn the_delete_delay_defaults_to_ten_minutes() {
    let path = write_config(
        "delete-default",
        "corpus_dir: ~/.local/share/corpus\ntelegram:\n  token: \"1:abc\"\n  allowed_chat_ids: [123]\n",
    );
    let telegram = config::load_telegram(&path).unwrap();
    assert_eq!(
        telegram.delete_after_secs,
        Some(config::DEFAULT_DELETE_AFTER_SECS)
    );
    assert_eq!(config::DEFAULT_DELETE_AFTER_SECS, 600);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_delete_delay_of_zero_is_kept_as_zero() {
    let path = write_config(
        "delete-zero",
        "corpus_dir: ~/.local/share/corpus\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\n  delete_after_secs: 0\n",
    );
    assert_eq!(
        config::load_telegram(&path).unwrap().delete_after_secs,
        Some(0),
        "zero means delete as soon as the reply is delivered"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn the_word_off_turns_the_cleanup_off() {
    let path = write_config(
        "delete-off",
        "corpus_dir: ~/.local/share/corpus\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\n  delete_after_secs: off\n",
    );
    assert_eq!(
        config::load_telegram(&path).unwrap().delete_after_secs,
        None
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn any_other_word_for_the_delete_delay_names_the_key() {
    let path = write_config(
        "delete-typo",
        "corpus_dir: ~/.local/share/corpus\ntelegram:\n  token: \"1:abc\"\n  \
         allowed_chat_ids: [123]\n  delete_after_secs: of\n",
    );
    let text = message(&path);
    assert!(text.contains("telegram.delete_after_secs"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
