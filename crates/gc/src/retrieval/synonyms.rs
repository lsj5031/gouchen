//! The synonym table: a kind word in a query, the `doc_kind` it names and the
//! words its documents use. Plain data, reviewed like code, no model.
//!
//! Stage 1 will fill `doc_kind` and this table will compare it. Until then the
//! kind is only its word list, which is why the words are the point.

/// One kind word: what a query may say, the kind it means, and the words the
/// documents themselves use.
pub struct KindWord {
    /// Phrases a query may contain, lower case. A CJK phrase matches inside a
    /// longer run (`水费` inside `水费单`); an ASCII phrase matches on a word
    /// boundary (`bill`, not `billing`).
    pub words: &'static [&'static str],
    /// The `doc_kind` this names, with stage 1's names.
    pub kind: &'static str,
    /// What the documents call it. These become the filter's alternatives and
    /// extra ranking words, so a Chinese query can reach English text.
    pub synonyms: &'static [&'static str],
}

pub const KINDS: &[KindWord] = &[
    KindWord {
        words: &[
            "水费",
            "水費",
            "水费单",
            "水费单",
            "water bill",
            "water rates",
        ],
        kind: "bill",
        synonyms: &["watercare", "water bill", "water", "水费"],
    },
    KindWord {
        words: &["电费", "電費", "power bill", "electricity bill"],
        kind: "bill",
        synonyms: &["power bill", "electricity", "电费"],
    },
    KindWord {
        words: &["煤气费", "gas bill"],
        kind: "bill",
        synonyms: &["gas bill", "gas", "煤气"],
    },
    KindWord {
        words: &["bill", "账单", "帳單"],
        kind: "bill",
        synonyms: &["bill", "tax invoice", "statement"],
    },
    KindWord {
        words: &["invoice", "发票", "發票", "tax invoice"],
        kind: "invoice",
        synonyms: &["tax invoice", "invoice", "statement"],
    },
    KindWord {
        words: &["receipt", "收据", "收據"],
        kind: "receipt",
        synonyms: &["receipt", "tax invoice"],
    },
    KindWord {
        words: &["statement", "对账单", "對賬單", "结单", "結單"],
        kind: "statement",
        synonyms: &["statement", "tax invoice", "account"],
    },
    KindWord {
        words: &["律师费", "律師費", "legal fee", "legal fees"],
        kind: "invoice",
        synonyms: &["legal fee", "legal fees", "solicitor", "律师费"],
    },
    KindWord {
        words: &["保单", "保單"],
        kind: "contract",
        synonyms: &["insurance policy", "policy schedule", "保单"],
    },
    KindWord {
        words: &["车险", "車險", "car insurance", "vehicle insurance"],
        kind: "contract",
        synonyms: &[
            "motor vehicle insurance",
            "car insurance",
            "vehicle insurance",
            "车险",
        ],
    },
    KindWord {
        words: &["contract", "合同", "契约", "契約"],
        kind: "contract",
        synonyms: &["contract", "agreement", "合同"],
    },
    KindWord {
        words: &["退税", "退稅", "tax refund", "refund"],
        kind: "statement",
        synonyms: &["refund", "tax refund", "退税"],
    },
    KindWord {
        words: &["工资", "payslip", "pay slip"],
        kind: "statement",
        synonyms: &["payslip", "pay slip", "salary", "工资"],
    },
];

/// A CJK phrase matches anywhere; an ASCII phrase must sit on a boundary.
pub fn matches_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    if needle.is_ascii() {
        let mut from = 0;
        while let Some(index) = haystack[from..].find(needle) {
            let start = from + index;
            let end = start + needle.len();
            let before = haystack[..start].chars().next_back();
            let after = haystack[end..].chars().next();
            let clear = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
            if clear(before) && clear(after) {
                return true;
            }
            from = end;
        }
        false
    } else {
        haystack.contains(needle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chinese_run_is_found_inside_a_longer_one() {
        assert!(matches_word("水费单", "水费"));
        assert!(!matches_word("水费单", "电费"));
    }

    #[test]
    fn an_english_word_needs_a_boundary() {
        assert!(matches_word("water bill", "bill"));
        assert!(!matches_word("billing", "bill"));
        assert!(matches_word("invoice 4021876", "invoice"));
    }

    #[test]
    fn an_empty_needle_matches_nothing() {
        assert!(!matches_word("bill", ""));
    }

    #[test]
    fn every_entry_has_words_and_synonyms() {
        for entry in KINDS {
            assert!(!entry.words.is_empty(), "{}", entry.kind);
            assert!(!entry.synonyms.is_empty(), "{}", entry.kind);
        }
    }
}
