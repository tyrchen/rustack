//! Concurrency of the memory-pressure spill, over the public API of the provider.
//!
//! The process-wide memory governor gets a budget of one byte, so every new item above the
//! accounting stride pushes a partition out of memory while other threads work on it. The tests
//! compare what the provider answers with a model of what it has acknowledged.
//!
//! These tests are a binary of their own because the governor belongs to the process.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Barrier, Mutex, Once,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use rustack_core::memory_governor::GlobalMemoryGovernor;
use rustack_dynamodb_core::{config::DynamoDBConfig, provider::RustackDynamoDB};
use rustack_dynamodb_model::AttributeValue;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const TABLE: &str = "Spill";
/// Partitions whose items are written once and from then on only overwritten.
const STABLE_PARTITIONS: usize = 4;
/// Items of one writer in each stable partition.
const ITEMS_PER_WRITER: usize = 6;
const WRITERS: usize = 4;
/// Partitions whose large items come and go; each new item is above the budget.
const CHURN_THREADS: usize = 2;
const CHURN_PARTITIONS: usize = 12;
const CHURN_PAYLOAD_BYTES: usize = 70 * 1024;
const ROUNDS_OF_WRITES: usize = 40;

type Item = HashMap<String, AttributeValue>;
/// Acknowledged state: (partition key, sort key) to version.
type Model = BTreeMap<(String, String), usize>;

fn use_tiny_budget() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| GlobalMemoryGovernor::global().set_limit_bytes(1));
}

fn input<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("valid request")
}

fn provider_with_table() -> RustackDynamoDB {
    use_tiny_budget();
    let provider = RustackDynamoDB::new(DynamoDBConfig::default());
    provider
        .handle_create_table(input(json!({
            "TableName": TABLE,
            "KeySchema": [
                {"AttributeName": "pk", "KeyType": "HASH"},
                {"AttributeName": "sk", "KeyType": "RANGE"}
            ],
            "AttributeDefinitions": [
                {"AttributeName": "pk", "AttributeType": "S"},
                {"AttributeName": "sk", "AttributeType": "S"},
                {"AttributeName": "owner", "AttributeType": "S"}
            ],
            "GlobalSecondaryIndexes": [{
                "IndexName": "ByOwner",
                "KeySchema": [
                    {"AttributeName": "owner", "KeyType": "HASH"},
                    {"AttributeName": "sk", "KeyType": "RANGE"}
                ],
                "Projection": {"ProjectionType": "ALL"}
            }],
            "BillingMode": "PAY_PER_REQUEST"
        })))
        .expect("create table");
    provider
}

fn put(provider: &RustackDynamoDB, pk: &str, sk: &str, version: usize, payload: &str) {
    provider
        .handle_put_item(input(json!({"TableName": TABLE, "Item": {
            "pk": {"S": pk}, "sk": {"S": sk}, "owner": {"S": pk},
            "version": {"N": version.to_string()}, "payload": {"S": payload}
        }})))
        .expect("put");
}

fn get(provider: &RustackDynamoDB, pk: &str, sk: &str) -> Option<Item> {
    provider
        .handle_get_item(input(json!({
            "TableName": TABLE, "Key": {"pk": {"S": pk}, "sk": {"S": sk}}, "ConsistentRead": true
        })))
        .expect("get")
        .item
}

fn delete(provider: &RustackDynamoDB, pk: &str, sk: &str) -> bool {
    let output = provider
        .handle_delete_item(input(json!({
            "TableName": TABLE, "Key": {"pk": {"S": pk}, "sk": {"S": sk}},
            "ReturnValues": "ALL_OLD"
        })))
        .expect("delete");
    !output.attributes.is_empty()
}

fn query(provider: &RustackDynamoDB, pk: &str) -> Vec<Item> {
    provider
        .handle_query(input(json!({
            "TableName": TABLE, "KeyConditionExpression": "pk = :pk", "ConsistentRead": true,
            "ExpressionAttributeValues": {":pk": {"S": pk}}
        })))
        .expect("query")
        .items
        .unwrap_or_default()
}

fn scan(provider: &RustackDynamoDB, index: Option<&str>) -> Vec<Item> {
    let mut items = Vec::new();
    let mut start = json!({});
    loop {
        let mut request = json!({"TableName": TABLE, "ExclusiveStartKey": start});
        if let Some(index) = index {
            request["IndexName"] = json!(index);
        }
        let page = provider.handle_scan(input(request)).expect("scan");
        items.extend(page.items.unwrap_or_default());
        if page.last_evaluated_key.is_empty() {
            return items;
        }
        start = serde_json::to_value(page.last_evaluated_key).expect("key");
    }
}

fn text<'a>(item: &'a Item, name: &str) -> &'a str {
    match item.get(name) {
        Some(AttributeValue::S(value) | AttributeValue::N(value)) => value,
        _ => "",
    }
}

fn version(item: &Item) -> usize {
    text(item, "version").parse().expect("version")
}

fn as_model(items: &[Item]) -> Model {
    items
        .iter()
        .map(|item| {
            let key = (text(item, "pk").to_owned(), text(item, "sk").to_owned());
            (key, version(item))
        })
        .collect()
}

/// Broken promises of one run, by kind.
#[derive(Debug, Default)]
struct Violations(Mutex<BTreeMap<&'static str, usize>>);

impl Violations {
    fn check(&self, kept: bool, promise: &'static str) {
        if !kept {
            *self
                .0
                .lock()
                .expect("violations")
                .entry(promise)
                .or_default() += 1;
        }
    }
}

fn stable_partition(index: usize) -> String {
    format!("stable#{index}")
}

/// Overwrite the writer's own items; each must read back as acknowledged, before and after.
fn overwrite(provider: &RustackDynamoDB, writer: usize, violations: &Violations) -> Model {
    let mut acknowledged = Model::new();
    for round in 1..=ROUNDS_OF_WRITES {
        for partition in 0..STABLE_PARTITIONS {
            let pk = stable_partition(partition);
            for item in 0..ITEMS_PER_WRITER {
                let sk = format!("w{writer}#{item}");
                let expected = acknowledged.get(&(pk.clone(), sk.clone())).copied();
                let found = get(provider, &pk, &sk).as_ref().map(version);
                violations.check(
                    found == expected.or(Some(0)),
                    "a get returns the last acknowledged write",
                );
                put(provider, &pk, &sk, round, &"x".repeat(200));
                acknowledged.insert((pk.clone(), sk), round);
            }
        }
    }
    acknowledged
}

/// Insert and delete items above the budget, so that partitions are spilled all the time.
fn churn(
    provider: &RustackDynamoDB,
    thread: usize,
    stop: &AtomicBool,
    violations: &Violations,
) -> Model {
    let payload = "y".repeat(CHURN_PAYLOAD_BYTES);
    let mut acknowledged = Model::new();
    let mut turn = 0;
    while !stop.load(Ordering::Relaxed) {
        turn += 1;
        let pk = format!("churn#{thread}#{}", turn % CHURN_PARTITIONS);
        let sk = format!("s{}", turn % 3);
        let key = (pk.clone(), sk.clone());
        if acknowledged.remove(&key).is_some() {
            violations.check(
                delete(provider, &pk, &sk),
                "a delete finds the item that was written",
            );
        } else {
            put(provider, &pk, &sk, turn, &payload);
            acknowledged.insert(key, turn);
        }
    }
    acknowledged
}

fn transact(provider: &RustackDynamoDB, violations: &Violations) -> Model {
    let mut acknowledged = Model::new();
    for round in 1..=ROUNDS_OF_WRITES * 4 {
        let writes: Vec<Value> = (0..STABLE_PARTITIONS)
            .map(|partition| {
                json!({"Put": {"TableName": TABLE, "Item": {
                    "pk": {"S": stable_partition(partition)}, "sk": {"S": "transaction"},
                    "owner": {"S": stable_partition(partition)},
                    "version": {"N": round.to_string()}
                }}})
            })
            .collect();
        let result = provider.handle_transact_write_items(input(json!({"TransactItems": writes})));
        violations.check(result.is_ok(), "a transaction without conditions commits");
        for partition in 0..STABLE_PARTITIONS {
            acknowledged.insert(
                (stable_partition(partition), "transaction".to_owned()),
                round,
            );
        }
    }
    acknowledged
}

fn read_transaction(provider: &RustackDynamoDB, violations: &Violations) {
    let reads: Vec<Value> = (0..STABLE_PARTITIONS)
        .map(|partition| {
            json!({"Get": {"TableName": TABLE, "Key": {
                "pk": {"S": stable_partition(partition)}, "sk": {"S": "transaction"}
            }}})
        })
        .collect();
    let output = provider
        .handle_transact_get_items(input(json!({"TransactItems": reads})))
        .expect("transact get");
    let versions: Vec<Option<usize>> = output
        .responses
        .unwrap_or_default()
        .iter()
        .map(|response| response.item.as_ref().map(version))
        .collect();
    violations.check(
        versions.iter().all(|v| v.is_some() && *v == versions[0]),
        "a transactional read sees all of a transaction",
    );
}

/// One run of all the threads; returns the promises it saw broken. Adds to `spills_seen` how often
/// a reader found partitions spilled.
fn run_against_model(spills_seen: &AtomicUsize) -> BTreeMap<&'static str, usize> {
    let provider = provider_with_table();
    let stable_items = WRITERS * ITEMS_PER_WRITER + 1;
    for partition in 0..STABLE_PARTITIONS {
        let pk = stable_partition(partition);
        for writer in 0..WRITERS {
            for item in 0..ITEMS_PER_WRITER {
                put(&provider, &pk, &format!("w{writer}#{item}"), 0, "");
            }
        }
        put(&provider, &pk, "transaction", 0, "");
    }

    let violations = Violations::default();
    let stop = AtomicBool::new(false);
    let mut model = Model::new();
    thread::scope(|scope| {
        let (provider, violations, stop) = (&provider, &violations, &stop);
        let churners: Vec<_> = (0..CHURN_THREADS)
            .map(|thread| scope.spawn(move || churn(provider, thread, stop, violations)))
            .collect();
        for reader in 0..2 {
            scope.spawn(move || {
                let mut turn = reader;
                while !stop.load(Ordering::Relaxed) {
                    turn += 1;
                    let spilled = provider.stats().tables[0].spilled_partition_count;
                    spills_seen.fetch_add(usize::from(spilled > 0), Ordering::Relaxed);
                    let items = query(provider, &stable_partition(turn % STABLE_PARTITIONS));
                    violations.check(
                        items.len() == stable_items,
                        "a query returns every item of a partition that is only overwritten",
                    );
                    read_transaction(provider, violations);
                }
            });
        }
        scope.spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let items = scan(provider, None);
                let stable = items
                    .iter()
                    .filter(|item| text(item, "pk").starts_with("stable"))
                    .count();
                violations.check(
                    stable == STABLE_PARTITIONS * stable_items,
                    "a scan returns every item that is only overwritten",
                );
            }
        });
        let mut writers: Vec<_> = (0..WRITERS)
            .map(|writer| scope.spawn(move || overwrite(provider, writer, violations)))
            .collect();
        writers.push(scope.spawn(move || transact(provider, violations)));
        for writer in writers {
            model.append(&mut writer.join().expect("writer"));
        }
        stop.store(true, Ordering::Relaxed);
        for churner in churners {
            model.append(&mut churner.join().expect("churner"));
        }
    });

    let items = scan(&provider, None);
    violations.check(
        as_model(&items) == model,
        "the table holds what was acknowledged",
    );
    violations.check(
        as_model(&scan(&provider, Some("ByOwner"))) == model,
        "the index holds what was acknowledged",
    );
    let description = provider
        .handle_describe_table(input(json!({"TableName": TABLE})))
        .expect("describe")
        .table
        .expect("table");
    violations.check(
        description.item_count == i64::try_from(model.len()).ok(),
        "the item count is the number of items",
    );
    let size: u64 = items
        .iter()
        .map(rustack_dynamodb_core::storage::calculate_item_size)
        .sum();
    violations.check(
        description.table_size_bytes == i64::try_from(size).ok(),
        "the table size is the size of the items",
    );
    violations.0.into_inner().expect("violations")
}

fn assert_runs_keep_every_promise(runs: usize) {
    let spills_seen = AtomicUsize::new(0);
    let mut broken_runs = 0;
    let mut total: BTreeMap<&'static str, usize> = BTreeMap::new();
    for _ in 0..runs {
        let violations = run_against_model(&spills_seen);
        broken_runs += usize::from(!violations.is_empty());
        for (promise, _) in violations {
            *total.entry(promise).or_default() += 1;
        }
    }
    assert_eq!(
        broken_runs, 0,
        "{broken_runs} of {runs} runs broke a promise; runs by promise: {total:#?}"
    );
    assert!(
        spills_seen.into_inner() > 0,
        "the runs are meant to be under memory pressure"
    );
}

#[test]
fn test_should_keep_every_acknowledged_write_beside_spills() {
    assert_runs_keep_every_promise(5);
}

#[test]
#[ignore = "soak test, takes minutes"]
fn test_should_keep_every_acknowledged_write_beside_spills_for_many_runs() {
    assert_runs_keep_every_promise(200);
}

/// Write each new partition with two concurrent batches, beside a writer of large items in the same
/// table. Returns how many first queries were wrong, and how many partitions stayed wrong.
fn run_batches_into_new_partitions(partitions: usize) -> (usize, usize) {
    const ITEMS_PER_BATCH: usize = 25;
    let provider = provider_with_table();
    let violations = Violations::default();
    let stop = AtomicBool::new(false);
    let wrong_at_first = AtomicUsize::new(0);
    let expected: Vec<String> = (0..2 * ITEMS_PER_BATCH)
        .map(|item| format!("s{item:02}"))
        .collect();
    let is_complete = |partition: usize| {
        let items = query(&provider, &format!("new#{partition}"));
        items.iter().map(|item| text(item, "sk")).eq(&expected)
    };
    let write_batch = |partition: usize, batch: usize| {
        let writes: Vec<Value> = expected
            .iter()
            .skip(batch * ITEMS_PER_BATCH)
            .take(ITEMS_PER_BATCH)
            .map(|sk| {
                json!({"PutRequest": {"Item": {
                    "pk": {"S": format!("new#{partition}")}, "sk": {"S": sk},
                    "version": {"N": "1"}
                }}})
            })
            .collect();
        let output = provider
            .handle_batch_write_item(input(json!({"RequestItems": {TABLE: writes}})))
            .expect("batch write");
        assert!(output.unprocessed_items.is_empty());
    };

    thread::scope(|scope| {
        let churner = scope.spawn(|| churn(&provider, 0, &stop, &violations));
        for partition in 0..partitions {
            let start = Barrier::new(2);
            thread::scope(|batches| {
                for batch in 0..2 {
                    let (start, write_batch) = (&start, &write_batch);
                    batches.spawn(move || {
                        start.wait();
                        write_batch(partition, batch);
                    });
                }
            });
            if !is_complete(partition) {
                wrong_at_first.fetch_add(1, Ordering::Relaxed);
            }
        }
        stop.store(true, Ordering::Relaxed);
        churner.join().expect("churner");
    });
    let wrong_for_good = (0..partitions).filter(|p| !is_complete(*p)).count();
    (wrong_at_first.into_inner(), wrong_for_good)
}

#[test]
fn test_should_keep_two_concurrent_batches_into_a_new_partition() {
    assert_eq!(run_batches_into_new_partitions(1_000), (0, 0));
}

#[test]
#[ignore = "soak test, takes minutes"]
fn test_should_keep_two_concurrent_batches_into_a_new_partition_for_many_partitions() {
    assert_eq!(run_batches_into_new_partitions(6_000), (0, 0));
}

#[test]
fn test_should_release_the_memory_of_a_deleted_table() {
    // The other tests of this binary share the governor, so look at the growth over many tables
    // that is far above what they hold.
    use_tiny_budget();
    let used = || GlobalMemoryGovernor::global().used_bytes();
    let before = used();
    let created = AtomicUsize::new(0);
    for _ in 0..50 {
        let provider = provider_with_table();
        for item in 0..15 {
            put(
                &provider,
                &format!("p{item}"),
                "s",
                0,
                &"z".repeat(300 * 1024),
            );
            created.fetch_add(300 * 1024, Ordering::Relaxed);
        }
        provider
            .handle_delete_table(input(json!({"TableName": TABLE})))
            .expect("delete table");
    }
    let leaked = used().saturating_sub(before);
    assert!(
        leaked < created.load(Ordering::Relaxed) as u64 / 4,
        "{leaked} bytes of deleted tables are still accounted"
    );
}

#[test]
fn test_should_export_and_back_up_a_table_larger_than_one_page() {
    let provider = provider_with_table();
    for item in 0..40 {
        put(
            &provider,
            &format!("p{item}"),
            "s",
            item,
            &"z".repeat(CHURN_PAYLOAD_BYTES),
        );
    }

    let backup = provider
        .handle_create_backup(input(json!({"TableName": TABLE, "BackupName": "all"})))
        .expect("backup")
        .backup_details
        .backup_arn;
    let described = provider
        .handle_describe_backup(input(json!({"BackupArn": backup})))
        .expect("describe backup")
        .backup_description;
    assert_eq!(described.source_table_details.item_count, 40);

    let snapshot =
        serde_json::to_value(provider.export_snapshot().expect("export")).expect("snapshot");
    for table in snapshot["tables"].as_array().expect("tables") {
        assert_eq!(table["items"].as_array().map(Vec::len), Some(40));
    }
}
