use std::collections::BTreeSet;

use nova_core::{Document, NovaId, NovaValue};
use nova_executor::{execute, ExecutionBackend, ExecutionResult, MemoryBackend};
use nova_query::parse;
use novadb_audit_harness::{emit, json_bool, json_num, json_string};

fn id(value: u64) -> NovaId {
    NovaId::new(value, [value as u8; 8])
}

fn document(
    seed: u64,
    name: &str,
    age: i64,
    score: i64,
    active: bool,
    city: &str,
    tags: &[&str],
) -> Document {
    let mut doc = Document::new(id(seed));
    doc.insert("name", name.into());
    doc.insert("age", age.into());
    doc.insert("score", score.into());
    doc.insert("active", active.into());
    doc.insert("city", city.into());
    doc.insert(
        "tags",
        NovaValue::Array(tags.iter().map(|tag| NovaValue::from(*tag)).collect()),
    );
    let mut nested = Document::new(id(seed + 100));
    nested.insert("state", "Odisha".into());
    nested.insert("zone", (seed as i64).into());
    doc.insert("nested", nested.into());
    doc.insert("nil", NovaValue::Null);
    doc.insert("rank", (seed as i64).into());
    doc
}

fn seeded() -> MemoryBackend {
    let mut backend = MemoryBackend::new();
    backend.create_collection("c").unwrap();
    for doc in [
        document(1, "Ada", 36, 91, true, "Pune", &["rust", "db"]),
        document(2, "Bob", 27, 72, false, "Delhi", &["python"]),
        document(3, "Chandra", 41, 88, true, "Pune", &["rust"]),
        document(4, "Devi", 19, 95, true, "Kolkata", &[]),
        document(5, "Eve", 55, 60, false, "Delhi", &["db", "rust"]),
    ] {
        backend.insert("c", doc).unwrap();
    }
    // A document without rank/nil/tags to exercise missing paths.
    let mut sparse = Document::new(id(6));
    sparse.insert("name", "Sparse".into());
    sparse.insert("age", 30.into());
    sparse.insert("score", 85.into());
    sparse.insert("active", true.into());
    sparse.insert("city", "Pune".into());
    backend.insert("c", sparse).unwrap();
    backend
}

fn doc_ids(result: &Result<ExecutionResult, nova_core::error::NovaError>) -> Vec<u64> {
    match result {
        Ok(ExecutionResult::Documents(documents)) => documents
            .iter()
            .map(|document| document.id().timestamp_ms())
            .collect(),
        _ => Vec::new(),
    }
}

fn run(source: &str) -> Result<ExecutionResult, nova_core::error::NovaError> {
    let mut backend = seeded();
    let query = parse(source).map_err(|error| {
        nova_core::error::NovaError::InvalidArgument(format!("unexpected parse error: {error}"))
    })?;
    execute(&query, &mut backend)
}

fn case(name: &str, source: &str, expected: Result<Vec<u64>, &str>) {
    let actual = run(source);
    let passed = match &expected {
        Ok(ids) => matches!(&actual, Ok(ExecutionResult::Documents(_))) && doc_ids(&actual) == *ids,
        Err(fragment) => match &actual {
            Err(error) => error.to_string().contains(fragment),
            Ok(_) => false,
        },
    };
    let expected_text = match &expected {
        Ok(ids) => format!("ids={ids:?}"),
        Err(fragment) => format!("error contains {fragment:?}"),
    };
    let actual_text = match &actual {
        Ok(result) => format!("{result:?}"),
        Err(error) => format!("{error}"),
    };
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string(name)),
        ("query", json_string(source)),
        ("passed", json_bool(passed)),
        ("expected", json_string(expected_text)),
        ("actual", json_string(actual_text)),
    ]);
}

fn main() {
    case("get-all", "c.get {}", Ok(vec![1, 2, 3, 4, 5, 6]));
    case("int-equality", "c.get { age == 36 }", Ok(vec![1]));
    case("int-float-strict", "c.get { age == 36.0 }", Ok(vec![]));
    case(
        "not-equal-cross-type",
        "c.get { age != 36.0 }",
        Ok(vec![1, 2, 3, 4, 5, 6]),
    );
    case(
        "missing-not-null",
        "c.get { rank != null }",
        Ok(vec![1, 2, 3, 4, 5, 6]),
    );
    case(
        "null-equality",
        "c.get { nil == null }",
        Ok(vec![1, 2, 3, 4, 5]),
    );
    case(
        "contains-string",
        "c.get { name != \"Sparse\" and tags contains \"rust\" }",
        Ok(vec![1, 3, 5]),
    );
    case(
        "contains-case-sensitive",
        "c.get { name != \"Sparse\" and tags contains \"Rust\" }",
        Ok(vec![]),
    );
    case(
        "contains-missing-field",
        "c.get { tags contains \"rust\" }",
        Ok(vec![1, 3, 5]),
    );
    case(
        "object-equality",
        "c.get { nested == {state: \"Odisha\", zone: 1} }",
        Ok(vec![1]),
    );
    case(
        "id-string-query",
        "c.get { _id == \"00000000000000010000000000000001\" }",
        Ok(vec![]),
    );
    case(
        "id-string-query-documented-behavior",
        &format!("c.get {{ _id == \"{}\" }}", id(1).to_hex()),
        Ok(vec![1]),
    );
    case(
        "id-string-prefixed-query-documented-behavior",
        &format!("c.get {{ _id == \"{}\" }}", id(1)),
        Ok(vec![1]),
    );
    case(
        "id-self-equality",
        "c.get { _id == _id }",
        Ok(vec![1, 2, 3, 4, 5, 6]),
    );
    case("ordering", "c.get { age < 40 }", Ok(vec![1, 2, 4, 6]));
    case(
        "boolean-precedence",
        "c.get { active == true and (score >= 90 or city == \"Delhi\") }",
        Ok(vec![1, 4]),
    );
    case(
        "short-circuit-and",
        "c.get { false and score / 0 > 1 }",
        Ok(vec![]),
    );
    case(
        "short-circuit-or",
        "c.get { true or score / 0 > 1 }",
        Ok(vec![1, 2, 3, 4, 5, 6]),
    );
    case(
        "division-by-zero",
        "c.get { score / 0 > 1 }",
        Err("division by zero"),
    );
    case(
        "integer-overflow",
        "c.get { 9223372036854775807 + 1 > 0 }",
        Err("overflow"),
    );
    case(
        "float-division-by-zero",
        "c.get { 1.0 / 0.0 > 0 }",
        Err("division by zero"),
    );
    case(
        "mixed-arithmetic",
        "c.get { score + 1.0 > 0 }",
        Err("matching numeric types"),
    );
    case("not-boolean", "c.get { not active }", Ok(vec![2, 5]));
    case(
        "not-integer",
        "c.get { not 1 }",
        Err("does not accept int64"),
    );
    case(
        "contains-scalar",
        "c.get { name contains \"A\" }",
        Err("must be an array"),
    );
    case(
        "sort-missing-null-int",
        "c.get {} | sort rank",
        Ok(vec![6, 1, 2, 3, 4, 5]),
    );
    case(
        "sort-desc-missing-null-int",
        "c.get {} | sort rank desc",
        Ok(vec![5, 4, 3, 2, 1, 6]),
    );
    case(
        "sort-stable-by-scan-order",
        "c.get {} | sort active",
        Ok(vec![2, 5, 1, 3, 4, 6]),
    );
    case(
        "sort-multikey",
        "c.get {} | sort city asc, score desc",
        Ok(vec![2, 5, 4, 1, 3, 6]),
    );
    case("limit-zero", "c.get {} | limit 0", Ok(vec![]));
    case("skip-huge", "c.get {} | skip 999999", Ok(vec![]));
    case(
        "skip-limit",
        "c.get {} | sort age | skip 2 | limit 2",
        Ok(vec![6, 1]),
    );

    // Update semantics use a fresh backend per case.
    let mut backend = seeded();
    let query = parse("c.update { name == \"Ada\" } | set age = age + 1, age = age * 2").unwrap();
    let update = execute(&query, &mut backend);
    let got_age = match execute(&parse("c.get { name == \"Ada\" }").unwrap(), &mut backend) {
        Ok(ExecutionResult::Documents(docs)) => docs[0].get("age").cloned(),
        other => {
            emit(&[
                ("suite", json_string("semantics")),
                ("case", json_string("update-sequential-assignment")),
                ("passed", json_bool(false)),
                ("expected", json_string("age=74")),
                ("actual", json_string(format!("{other:?}"))),
            ]);
            return;
        }
    };
    let passed =
        matches!(update, Ok(ExecutionResult::Updated(1))) && got_age == Some(NovaValue::Int64(74));
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("update-sequential-assignment")),
        ("passed", json_bool(passed)),
        ("expected", json_string("age=74")),
        ("actual", json_string(format!("age={got_age:?}"))),
    ]);

    let mut backend = seeded();
    let result = execute(
        &parse(
            "c.update { name == \"Bob\" } | set address.state = \"Delhi\", profile.verified = true",
        )
        .unwrap(),
        &mut backend,
    );
    let got = match execute(&parse("c.get { name == \"Bob\" }").unwrap(), &mut backend) {
        Ok(ExecutionResult::Documents(docs)) => format!("{:?}", docs[0].lookup("profile.verified")),
        other => format!("{other:?}"),
    };
    let passed = matches!(result, Ok(ExecutionResult::Updated(1))) && got == "Some(Boolean(true))";
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("update-creates-nested-object")),
        ("passed", json_bool(passed)),
        ("expected", json_string("profile.verified=true")),
        ("actual", json_string(got)),
    ]);

    let mut backend = seeded();
    let result = execute(
        &parse("c.update { _id == _id } | set _id = 1").unwrap(),
        &mut backend,
    );
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("update-id-rejected")),
        ("passed", json_bool(result.is_err())),
        ("expected", json_string("error")),
        ("actual", json_string(format!("{result:?}"))),
    ]);

    let mut backend = seeded();
    let update = execute(
        &parse("c.update { active == true } | sort age | limit 2 | set active = false").unwrap(),
        &mut backend,
    );
    let remaining = match execute(&parse("c.get { active == true }").unwrap(), &mut backend) {
        Ok(ExecutionResult::Documents(docs)) => doc_ids(&Ok(ExecutionResult::Documents(docs))),
        other => {
            emit(&[
                ("suite", json_string("semantics")),
                ("case", json_string("update-filter-sort-limit")),
                ("passed", json_bool(false)),
                ("expected", json_string("[3,6]")),
                ("actual", json_string(format!("{other:?}"))),
            ]);
            return;
        }
    };
    let passed = matches!(update, Ok(ExecutionResult::Updated(2))) && remaining == vec![1, 3];
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("update-filter-sort-limit")),
        ("passed", json_bool(passed)),
        ("expected", json_string("updated=2 remaining=[1,3]")),
        (
            "actual",
            json_string(format!("update={update:?} remaining={remaining:?}")),
        ),
    ]);

    let mut backend = seeded();
    let delete = execute(
        &parse("c.delete { active == false } | sort age | limit 1").unwrap(),
        &mut backend,
    );
    let remaining = match execute(&parse("c.get {}").unwrap(), &mut backend) {
        Ok(ExecutionResult::Documents(docs)) => doc_ids(&Ok(ExecutionResult::Documents(docs))),
        other => {
            emit(&[
                ("suite", json_string("semantics")),
                ("case", json_string("delete-filter-sort-limit")),
                ("passed", json_bool(false)),
                ("expected", json_string("[1,3,4,5,6]")),
                ("actual", json_string(format!("{other:?}"))),
            ]);
            return;
        }
    };
    let passed =
        matches!(delete, Ok(ExecutionResult::Deleted(1))) && remaining == vec![1, 3, 4, 5, 6];
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("delete-filter-sort-limit")),
        ("passed", json_bool(passed)),
        ("expected", json_string("deleted=1 remaining=[1,3,4,5,6]")),
        (
            "actual",
            json_string(format!("delete={delete:?} remaining={remaining:?}")),
        ),
    ]);

    // Insert + DDL behavior.
    let mut backend = MemoryBackend::new();
    let create = execute(&parse("create collection c").unwrap(), &mut backend);
    let duplicate = execute(&parse("create collection c").unwrap(), &mut backend);
    let drop_missing = execute(&parse("drop collection absent").unwrap(), &mut backend);
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("ddl-create-duplicate-drop-missing")),
        (
            "passed",
            json_bool(
                matches!(create, Ok(ExecutionResult::CollectionCreated(_)))
                    && matches!(
                        duplicate,
                        Err(nova_core::error::NovaError::AlreadyExists(_))
                    )
                    && matches!(drop_missing, Err(nova_core::error::NovaError::NotFound(_))),
            ),
        ),
        (
            "actual",
            json_string(format!(
                "create={create:?} duplicate={duplicate:?} drop_missing={drop_missing:?}"
            )),
        ),
    ]);

    let insert = execute(
        &parse("c.insert { name: \"Nested\", obj: {x: 1}, arr: [1, {y: 2}] }").unwrap(),
        &mut backend,
    );
    let inserted = match insert {
        Ok(ExecutionResult::Inserted(id)) => Some(id),
        _ => None,
    };
    let good = inserted.is_some_and(
        |id| matches!(backend.scan("c"), Ok(docs) if docs.len() == 1 && docs[0].id() == id),
    );
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("insert-nested-objects")),
        ("passed", json_bool(good)),
        ("actual", json_string(format!("inserted={inserted:?}"))),
    ]);

    // Delete-all behavior.
    let mut backend = seeded();
    let delete_all = execute(&parse("c.delete {}").unwrap(), &mut backend);
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("delete-all")),
        (
            "passed",
            json_bool(
                matches!(delete_all, Ok(ExecutionResult::Deleted(6)))
                    && backend.collection_len("c") == Some(0),
            ),
        ),
        ("actual", json_string(format!("{delete_all:?}"))),
    ]);

    // Projection shape checks.
    let mut backend = seeded();
    let projected = execute(
        &parse("c.get { name == \"Ada\" } | project name, nested.state").unwrap(),
        &mut backend,
    );
    let passed = match projected {
        Ok(ExecutionResult::Documents(ref docs)) => {
            docs.len() == 1
                && docs[0].get("name") == Some(&NovaValue::from("Ada"))
                && docs[0].lookup("nested.state") == Some(&NovaValue::from("Odisha"))
                && docs[0].lookup("nested.zone").is_none()
                && docs[0].get("age").is_none()
        }
        _ => false,
    };
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("projection-nested")),
        ("passed", json_bool(passed)),
        ("actual", json_string(format!("{projected:?}"))),
    ]);

    // Array/object ordering must be rejected, not panic.
    let mut backend = seeded();
    let sorted_array = execute(&parse("c.get {} | sort tags").unwrap(), &mut backend);
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("sort-array-rejected")),
        ("passed", json_bool(sorted_array.is_err())),
        ("actual", json_string(format!("{sorted_array:?}"))),
    ]);

    // Verify every scanned id is unique and deterministic.
    let mut backend = seeded();
    let first = doc_ids(&execute(&parse("c.get {}").unwrap(), &mut backend));
    let second = doc_ids(&execute(&parse("c.get {}").unwrap(), &mut backend));
    let unique: BTreeSet<u64> = first.iter().copied().collect();
    emit(&[
        ("suite", json_string("semantics")),
        ("case", json_string("scan-deterministic")),
        (
            "passed",
            json_bool(first == second && unique.len() == first.len() && first.len() == 6),
        ),
        (
            "actual",
            json_string(format!("first={first:?} second={second:?}")),
        ),
    ]);

    eprintln!("semantics cases complete; rows={}", 0);
    let _ = (json_num(0), json_bool(false));
}
