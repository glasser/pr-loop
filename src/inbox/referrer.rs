// The notification_referrer_id link parameter.
//
// UNOFFICIAL: this is reverse-engineered from the links on GitHub's own
// notifications page, is documented nowhere, and may stop working whenever
// GitHub changes it. Worst case the links still open the right page, just
// without the notification bar.
//
// A PR, issue or discussion page opened with `?notification_referrer_id=...`
// shows GitHub's notification bar (with the Done button) above the page. The
// id is "NT_" + base64 of the MessagePack value
//
//     [1, <your user id>, "Repository;<repo id>;Issue;<issue id>"]
//     [1, <your user id>, "Repository;<repo id>;Discussion;<discussion id>"]
//
// where the ids are GitHub's numeric database ids, and a pull request goes by
// the id of its issue (what `GET /repos/{repo}/issues/{number}` calls `id`; for
// a discussion, `GET /repos/{repo}/discussions/{number}`). GitHub's own links
// leave off the base64 padding; it accepts them either way.

use base64::Engine;

/// What a notification thread is about, by database id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    /// A PR (by its issue's id) or an issue.
    Issue(u64),
    Discussion(u64),
}

/// The referrer id for a PR/issue/discussion's notification thread.
pub fn notification_referrer_id(user_id: u64, repo_id: &str, subject: Subject) -> String {
    let subject = match subject {
        Subject::Issue(id) => format!("Repository;{};Issue;{}", repo_id, id),
        Subject::Discussion(id) => format!("Repository;{};Discussion;{}", repo_id, id),
    };
    let mut bytes = vec![0x93, 0x01]; // array of 3; the integer 1
    push_uint(&mut bytes, user_id);
    push_str(&mut bytes, subject.as_bytes());
    format!("NT_{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Whether `s` looks like one of ours (so it's safe to put in a URL).
pub fn is_referrer_id(s: &str) -> bool {
    s.strip_prefix("NT_").is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
    })
}

/// MessagePack unsigned integer, smallest encoding.
fn push_uint(out: &mut Vec<u8>, n: u64) {
    if n < 0x80 {
        out.push(n as u8);
    } else if n <= 0xff {
        out.extend([0xcc, n as u8]);
    } else if n <= 0xffff {
        out.push(0xcd);
        out.extend((n as u16).to_be_bytes());
    } else if n <= 0xffff_ffff {
        out.push(0xce);
        out.extend((n as u32).to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend(n.to_be_bytes());
    }
}

/// MessagePack string. GitHub's ids go from the short form straight to the
/// 16-bit-length one (the older MessagePack "raw" family, which has no
/// 8-bit-length form), so that's what this writes.
fn push_str(out: &mut Vec<u8>, s: &[u8]) {
    if s.len() < 32 {
        out.push(0xa0 | s.len() as u8);
    } else {
        out.push(0xda);
        out.extend((s.len() as u16).to_be_bytes());
    }
    out.extend(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(id: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(id.strip_prefix("NT_").unwrap()).unwrap()
    }

    #[test]
    fn synthetic_vector() {
        // [1, 12345, "Repository;678;Issue;90123"]: 0x93, 0x01, uint16 12345,
        // fixstr(26), then the string.
        let id = notification_referrer_id(12345, "678", Subject::Issue(90123));
        assert_eq!(id, "NT_kwHNMDm6UmVwb3NpdG9yeTs2Nzg7SXNzdWU7OTAxMjM=");
        let bytes = decode(&id);
        assert_eq!(&bytes[..6], &[0x93, 0x01, 0xcd, 0x30, 0x39, 0xa0 | 26]);
        assert_eq!(&bytes[6..], b"Repository;678;Issue;90123");
        assert!(is_referrer_id(&id));
    }

    #[test]
    fn discussions_go_by_their_discussion_id() {
        let id = notification_referrer_id(12345, "678", Subject::Discussion(90123));
        let bytes = decode(&id);
        let subject = b"Repository;678;Discussion;90123";
        assert_eq!(&bytes[..6], &[0x93, 0x01, 0xcd, 0x30, 0x39, 0xa0 | subject.len() as u8]);
        assert_eq!(&bytes[6..], subject);
        assert!(is_referrer_id(&id));
    }

    #[test]
    fn long_subjects_use_the_16_bit_length_form() {
        let id = notification_referrer_id(1_000_000, "123456789", Subject::Issue(3_000_000_000));
        let bytes = decode(&id);
        let subject = b"Repository;123456789;Issue;3000000000";
        assert_eq!(subject.len(), 37);
        assert_eq!(&bytes[..10], &[0x93, 0x01, 0xce, 0x00, 0x0f, 0x42, 0x40, 0xda, 0x00, 37]);
        assert_eq!(&bytes[10..], subject);
    }

    #[test]
    fn user_id_encodings() {
        let uint = |n: u64| {
            let mut v = Vec::new();
            push_uint(&mut v, n);
            v
        };
        assert_eq!(uint(5), [5]);
        assert_eq!(uint(127), [127]);
        assert_eq!(uint(128), [0xcc, 128]);
        assert_eq!(uint(255), [0xcc, 255]);
        assert_eq!(uint(256), [0xcd, 1, 0]);
        assert_eq!(uint(65_536), [0xce, 0, 1, 0, 0]);
        assert_eq!(uint(1 << 32), [0xcf, 0, 0, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn referrer_id_validation() {
        assert!(is_referrer_id("NT_abc+/=09"));
        for bad in ["", "NT_", "abc", "NT_a b", "NT_a&b", "NT_a%3D", "nt_abc"] {
            assert!(!is_referrer_id(bad), "{bad}");
        }
    }
}
