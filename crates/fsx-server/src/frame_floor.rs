// SPDX-License-Identifier: GPL-3.0-only
//! The smallest `maxFrame` an adapter may negotiate.
//!
//! A list result is the core's largest frame. Each list is bounded: four
//! character slots, sixteen memberships, and pages of sixteen stacks or
//! receipts. The floor is the largest of those results, built with every
//! field at its bound and encoded through the production serializer in a
//! `result` envelope with maximal identifiers. Text fields use four-byte
//! characters, which produce the most output a bounded label or name can:
//! every one of them refuses control characters, so JSON escaping can at
//! most double a one-byte character. A receipt's result is the union of
//! every durable command's result fields, which over-approximates each.
//!
//! An adapter that negotiates less than the floor is refused before the
//! welcome, instead of losing its link the first time a list grows.

use crate::calls::response_value;
use crate::serve::MIN_FRAME;
use crate::wire::Out;
use fsx_core::executor::Response;
use fsx_core::outcome::{Receipt, Status};
use fsx_core::roster::GroupView;
use fsx_core::storage::{CharacterSummary, GroupState, Membership, StackView};
use fsx_domain::groups::{Grade, GroupId, Label, MAX_GROUP_ID, MAX_MEMBERSHIPS};
use fsx_domain::identity::{DisplayName, MAX_NAME_CHARS, MAX_SLOTS, Slot};
use fsx_domain::inventory::{
    ContainerSlot, ContainerVersion, ItemId, MAX_KEY, MAX_LABEL_CHARS, MAX_SLOTS as BAG_SLOTS,
    MAX_STACK,
};
use fsx_types::ids::MAX_TOKEN;
use fsx_types::{CharacterId, MAX_AMOUNT, MAX_WIRE_INT, OperationId, RequestId, Sequence};
use serde_json::json;
use std::sync::OnceLock;

/// The largest decimal a revision, sequence, version or request ID takes.
const MAX_DECIMAL: u64 = i64::MAX as u64;
/// Receipts per `operation.recent` page.
const RECENT_PAGE: usize = fsx_core::recent::PAGE as usize;
/// Stacks per `inventory.list` page.
const BAG_PAGE: usize = fsx_core::inventory::PAGE as usize;

/// The smallest `maxFrame` the core accepts: the larger of the fixed-shape
/// bound and the largest list result.
pub fn required() -> u32 {
    static FLOOR: OnceLock<u32> = OnceLock::new();
    *FLOOR.get_or_init(|| {
        let largest = largest_list_results()
            .into_iter()
            .map(|(_, bytes)| bytes)
            .max()
            .unwrap_or(0);
        u32::try_from(largest).unwrap_or(u32::MAX).max(MIN_FRAME)
    })
}

/// The encoded payload size of each list method's largest result.
pub fn largest_list_results() -> Vec<(&'static str, usize)> {
    let out = Out {
        epoch: "f".repeat(32),
        link: "f".repeat(32),
    };
    let id = RequestId::new(MAX_DECIMAL).expect("the largest request ID");
    [
        ("character.list", characters()),
        ("operation.recent", recent()),
        ("inventory.list", inventory()),
        ("groups.list", groups()),
        ("inventory.list (container)", container()),
        ("inventory.drops", drops()),
        ("vehicle.list", vehicles()),
        ("money.history", history()),
        ("invoice.list", invoices()),
        ("data.get", data_page()),
        ("moderation.bans", bans()),
        ("data.getShared", shared_page()),
        ("data.listShared", shared_list()),
        ("groups.members", members()),
        // An account data page has a character page's bounds.
        ("data.getAccount", data_page()),
    ]
    .into_iter()
    .map(|(method, response)| {
        let value = response_value(response).expect("a list is a value");
        (method, out.value(&id, value).to_string().len())
    })
    .chain(std::iter::once((
        "inventory.catalog",
        out.value(&id, catalog()).to_string().len(),
    )))
    .chain(std::iter::once((
        "inventory.catalog (items)",
        out.value(&id, catalog_items()).to_string().len(),
    )))
    .chain(std::iter::once((
        "groups.catalog",
        out.value(&id, group_catalog()).to_string().len(),
    )))
    .collect()
}

/// A `data.getShared` page: a `data.get` page without a character, its keys
/// bound the same way.
fn shared_page() -> Response {
    let Response::Value(mut v) = data_page() else {
        unreachable!("data_page() builds a value")
    };
    if let Some(o) = v.as_object_mut() {
        o.remove("characterId");
    }
    v["nextCursor"] = format!("s1-{}-{}", key(fsx_domain::data::MAX_KEY), "f".repeat(16)).into();
    Response::Value(v)
}

/// A `data.listShared` page: 64 of the longest keys with the largest
/// versions and sizes.
fn shared_list() -> Response {
    use fsx_domain::data::{LIST_PAGE, MAX_KEY as MAX_DATA_KEY, MAX_VALUE_BYTES};
    let items: Vec<serde_json::Value> = (0..LIST_PAGE)
        .map(|_| {
            json!({"key": key(MAX_DATA_KEY), "version": MAX_DECIMAL.to_string(),
                   "size": MAX_VALUE_BYTES})
        })
        .collect();
    Response::Value(json!({
        "namespace": key(MAX_TOKEN),
        "items": items,
        "nextCursor": format!("l1-{}-{}", key(MAX_DATA_KEY), "f".repeat(16)),
    }))
}

/// A `groups.members` page, every field at its bound.
fn members() -> Response {
    use fsx_domain::groups::MEMBERS_PAGE;
    let items: Vec<serde_json::Value> = (0..MEMBERS_PAGE)
        .map(|_| {
            json!({"characterId": key(MAX_TOKEN), "displayName": wide(MAX_NAME_CHARS),
                   "grade": 255, "online": false})
        })
        .collect();
    Response::Value(json!({
        "groupId": key(MAX_GROUP_ID),
        "items": items,
        "nextCursor": format!("m1-{}-{}", key(MAX_TOKEN), "f".repeat(16)),
    }))
}

/// A `groups.catalog` page: every grade of the page in a group of its own,
/// each at its bound, and the most types.
fn group_catalog() -> serde_json::Value {
    use crate::groups_ext::{CATALOG_PAGE, grade_entry, group_entry};
    use fsx_domain::groups::{MAX_LABEL_CHARS, MAX_TYPE, MAX_TYPES};
    let amount = MAX_AMOUNT.to_string();
    let groups: Vec<serde_json::Value> = (0..CATALOG_PAGE)
        .map(|_| {
            let mut g = group_entry(
                &key(MAX_GROUP_ID),
                &wide(MAX_LABEL_CHARS),
                &key(MAX_TYPE),
                // null, wider than any grade.
                None,
                true,
                Some(255),
            );
            g["grades"] = json!([grade_entry(
                255,
                &wide(MAX_LABEL_CHARS),
                &amount,
                Some(&amount)
            )]);
            g
        })
        .collect();
    let types: Vec<serde_json::Value> = (0..=MAX_TYPES)
        .map(|_| json!({"type": key(MAX_TYPE), "maxMemberships": 16, "primary": true}))
        .collect();
    json!({
        "configDigest": "f".repeat(64),
        "types": types,
        "groups": groups,
        "nextCursor": format!("g1-{}-{}", 1u32 << 20, "f".repeat(16)),
    })
}

/// A `money.history` page, every field at its bound.
fn history() -> Response {
    use fsx_domain::money::{AccountKind, Counterparty, MAX_KIND, MAX_REASON};
    let one = |n: u64| fsx_core::money::HistoryEntry {
        ledger: format!("tx{MAX_DECIMAL}"),
        sequence: MAX_DECIMAL - n,
        line: 16,
        kind: AccountKind::parse(&key(MAX_KIND)).expect("a kind"),
        amount: -(MAX_AMOUNT as i64),
        counterparty: Counterparty::Character,
        reason: key(MAX_REASON),
        at_ms: i64::MAX,
    };
    Response::History {
        items: (0..u64::from(fsx_core::money::PAGE)).map(one).collect(),
        next: Some(format!("v1-{MAX_DECIMAL}-16-{}", "f".repeat(16))),
    }
}

/// The widest `fromLabel` of a resource invoice: 64 characters of four UTF-8
/// bytes each.
fn widest_label() -> String {
    "\u{1D11E}".repeat(fsx_domain::money::MAX_INVOICE_LABEL)
}

/// An `invoice.list` page, every field at its bound: a resource's invoice
/// with its label is wider than a character's.
fn invoices() -> Response {
    use fsx_domain::money::{InvoiceFrom, InvoiceId, InvoiceStatus, MAX_REASON};
    let one = |n: u64| fsx_core::money::InvoiceView {
        invoice: InvoiceId::from_sequence(MAX_DECIMAL - n),
        sequence: MAX_DECIMAL - n,
        from: InvoiceFrom::Resource(
            fsx_types::ResourceName::parse(&key(MAX_TOKEN)).expect("a resource"),
        ),
        label: Some(widest_label()),
        group: Some(GroupId::parse(&key(MAX_GROUP_ID)).expect("a group")),
        to: CharacterId::parse(&key(MAX_TOKEN)).expect("a character"),
        amount: MAX_AMOUNT,
        currency: fsx_domain::economy::Currency::parse("XXX").expect("a currency"),
        reason: key(MAX_REASON),
        status: InvoiceStatus::Cancelled,
        created_ms: i64::MAX,
        closed_ms: Some(i64::MAX),
    };
    Response::Invoices {
        items: (0..u64::from(fsx_core::money::PAGE)).map(one).collect(),
        next: Some(format!("v1-{MAX_DECIMAL}-{}", "f".repeat(16))),
    }
}

/// A `data.get` page: the most keys a page holds, each of the longest key and
/// version, sharing the page's value bytes. Values are stored in their
/// canonical encoding and re-encoded unchanged, so their text is exactly the
/// bytes the page counts.
fn data_page() -> Response {
    use fsx_domain::data::{MAX_KEY as MAX_DATA_KEY, PAGE, PAGE_BYTES};
    // `["…"]` is 4 bytes around its text.
    let value = json!(["x".repeat(PAGE_BYTES / PAGE - 4)]);
    debug_assert_eq!(value.to_string().len(), PAGE_BYTES / PAGE);
    let items: Vec<serde_json::Value> = (0..PAGE)
        .map(|_| {
            json!({"key": key(MAX_DATA_KEY), "value": value.clone(),
                   "version": MAX_DECIMAL.to_string()})
        })
        .collect();
    Response::Value(json!({
        "characterId": key(MAX_TOKEN),
        "namespace": key(MAX_TOKEN),
        "items": items,
        "nextCursor": format!("d1-{}-{}", key(MAX_DATA_KEY), "f".repeat(16)),
    }))
}

/// A `moderation.bans` page, every field at its bound.
fn bans() -> Response {
    use fsx_domain::moderation::{MAX_REASON_CHARS, PAGE};
    let one = fsx_core::identity::BanView {
        ban: fsx_domain::moderation::BanId::parse(&format!("ban_{}", "f".repeat(16)))
            .expect("a ban ID"),
        account: fsx_types::AccountId::parse(&key(MAX_TOKEN)).expect("an account"),
        reason: wide(MAX_REASON_CHARS),
        created_at_ms: i64::MAX,
        until_ms: Some(i64::MAX),
        revoked_at_ms: Some(i64::MAX),
        active: false,
    };
    let items: Vec<serde_json::Value> = (0..PAGE)
        .map(|_| fsx_core::executor::ban_value(&one))
        .collect();
    Response::Value(json!({
        "items": items,
        "nextCursor": format!("b1-{}-ban_{}-{}", i64::MAX, "f".repeat(16), "f".repeat(16)),
    }))
}

/// A stash page: the bag page's stacks with the widest label.
fn container() -> Response {
    let Response::Inventory { items, next, .. } = inventory() else {
        unreachable!("inventory() builds a bag page")
    };
    Response::Container {
        page: fsx_core::containers::ContainerPage {
            kind: "stash",
            label: Some(wide(MAX_LABEL_CHARS)),
            slot_limit: BAG_SLOTS,
            mass_limit_g: fsx_domain::inventory::MAX_MASS_G,
            closed: false,
            version: fsx_domain::containers::SeenVersion::parse(&MAX_DECIMAL.to_string())
                .expect("a version"),
            stacks: items,
        },
        next,
    }
}

/// A page of open drops, every field at its bound.
fn drops() -> Response {
    use fsx_domain::containers::{Bucket, Centimetres, DropId, MAX_BUCKET, Position};
    let far = Centimetres::new(-1_999_999).expect("a coordinate");
    let one = |n: u64| fsx_core::containers::DropView {
        id: DropId::from_bits(u64::MAX - n),
        position: Position {
            x: far,
            y: far,
            z: far,
        },
        bucket: Bucket::new(MAX_BUCKET).expect("a bucket"),
        version: ContainerVersion::new(MAX_DECIMAL).expect("a version"),
        used_slots: BAG_SLOTS,
        mass_g: u64::from(fsx_domain::inventory::MAX_MASS_G),
        expires_at: Some(i64::MAX),
    };
    Response::Drops {
        items: (0..BAG_PAGE as u64).map(one).collect(),
        next: Some(format!("d1-{}-{}", DropId::from_bits(0), "f".repeat(16))),
    }
}

/// A catalog page of items, every field at its bound: the widest label and
/// a use naming the most statuses with the longest IDs and widest deltas.
fn catalog_items() -> serde_json::Value {
    use crate::containers::{CATALOG_PAGE, Entry, catalog_value};
    use crate::inventory::UseConfig;
    let status: std::collections::BTreeMap<String, i64> = (0..fsx_domain::status::MAX_STATUSES)
        .map(|n| {
            (
                format!("{}{n:02}", key(MAX_KEY - 2)),
                -fsx_domain::status::MAX_EFFECT_POINTS,
            )
        })
        .collect();
    let use_ = UseConfig {
        consume: fsx_domain::status::MAX_CONSUME,
        status,
        handler: Some(key(MAX_TOKEN)),
    };
    let weapon = crate::items::WeaponConfig {
        hash: format!("WEAPON_{}", "W".repeat(41)),
        ammo_item: Some(key(MAX_KEY)),
        throwable: true,
    };
    let ids: Vec<String> = (0..CATALOG_PAGE)
        .map(|n| format!("{}{n:02}", key(MAX_KEY - 2)))
        .collect();
    let label = wide(MAX_LABEL_CHARS);
    let entries: Vec<Entry<'_>> = ids
        .iter()
        .map(|id| Entry::Item {
            id,
            label: &label,
            mass_g: fsx_domain::inventory::MAX_MASS_G,
            stack_limit: 100,
            use_: Some(&use_),
            unique: true,
            weapon: Some(&weapon),
        })
        .collect();
    catalog_value(
        &"f".repeat(64),
        None,
        &entries,
        Some(format!("c1-{}-{}", 1 << 20, "f".repeat(16))),
    )
}

/// A catalog page of stashes, every field at its bound.
fn catalog() -> serde_json::Value {
    use crate::containers::{CATALOG_PAGE, Entry, catalog_value};
    use crate::containers_config::{DropsConfig, StashConfig};
    use fsx_domain::containers::{DropSettings, StashDef, StashId, StashOwner};
    use fsx_domain::inventory::{ContainerLimits, Label as ItemLabel, MAX_MASS_G};
    let limits = ContainerLimits::new(BAG_SLOTS, MAX_MASS_G).expect("limits");
    let stash = |n: usize| StashConfig {
        label: wide(MAX_LABEL_CHARS),
        slot_limit: BAG_SLOTS,
        mass_limit_g: MAX_MASS_G,
        owner: "character".into(),
        group: Some(key(MAX_GROUP_ID)),
        min_grade: Some(255),
        on_duty: true,
        position: Some([-1_999_999; 3]),
        radius_cm: 4_999,
        def: StashDef {
            id: StashId::parse(&format!("{}{n:02}", key(MAX_KEY - 2))).expect("a stash ID"),
            label: ItemLabel::parse(&wide(MAX_LABEL_CHARS)).expect("a label"),
            limits,
            owner: StashOwner::Character,
            requirement: None,
        },
    };
    let stashes: Vec<(String, StashConfig)> = (0..CATALOG_PAGE)
        .map(|n| {
            let s = stash(n);
            (s.def.id.to_string(), s)
        })
        .collect();
    let entries: Vec<Entry<'_>> = stashes
        .iter()
        .map(|(id, stash)| Entry::Stash { id, stash })
        .collect();
    let drops = DropsConfig {
        slot_limit: BAG_SLOTS,
        mass_limit_g: MAX_MASS_G,
        lifetime_minutes: fsx_domain::containers::MAX_LIFETIME_MINUTES,
        clear_on_restart: true,
        settings: DropSettings::new(limits, 0, true).expect("drop settings"),
    };
    catalog_value(
        &"f".repeat(64),
        Some(&drops),
        &entries,
        Some(format!("c1-{}-{}", 1 << 20, "f".repeat(16))),
    )
}

/// The most statuses with the longest distinct IDs, each valued by `value`.
fn widest_statuses(value: impl Fn(usize) -> serde_json::Value) -> serde_json::Value {
    let ids = (0..fsx_domain::status::MAX_STATUSES).map(|n| format!("{}{n:02}", key(MAX_KEY - 2)));
    serde_json::Value::Object(ids.enumerate().map(|(n, id)| (id, value(n))).collect())
}

/// `n` four-byte characters: the longest text a bound of `n` characters
/// and `4 n` bytes allows.
fn wide(n: usize) -> String {
    "\u{1F600}".repeat(n)
}

/// A key of `n` lowercase letters.
fn key(n: usize) -> String {
    "k".repeat(n)
}

fn characters() -> Response {
    let one = |slot| CharacterSummary {
        id: CharacterId::parse(&key(MAX_TOKEN)).expect("a character ID"),
        slot: Slot::new(slot).expect("a slot"),
        display_name: DisplayName::parse(&wide(MAX_NAME_CHARS)).expect("a display name"),
    };
    Response::Characters((1..=MAX_SLOTS).map(one).collect())
}

/// The longest instance ID a result carries: storage mints every one as
/// `inst_` and 32 hex digits; wire input only names existing ones.
fn minted() -> String {
    format!("{}{}", fsx_domain::items::INSTANCE_PREFIX, "f".repeat(32))
}

/// The largest `operation.recent` page: the union of every durable
/// command's fields, with whichever extension is widest, since no result
/// carries more than one of them.
fn recent() -> Response {
    let instances: Vec<String> = (0..fsx_domain::items::MAX_UNIQUE_GRANT)
        .map(|_| minted())
        .collect();
    let holders: Vec<String> = (0..fsx_domain::vehicles::MAX_KEYS)
        .map(|_| key(MAX_TOKEN))
        .collect();
    let model = || key(fsx_domain::vehicles::MAX_KEY);
    let extensions = [
        // A grant of a unique item: its instances and their metadata.
        json!({"instanceIds": instances, "metadata": widest_metadata()}),
        // A resource-level grant of a unique item into a vehicle's part.
        json!({"instanceIds": instances, "metadata": widest_metadata(),
               "container": {"kind": "vehicle", "id": key(MAX_TOKEN), "part": "glovebox"}}),
        // A unique stack moved, taken or used, with a take's reason.
        json!({"instanceId": minted(), "metadata": widest_metadata(),
               "reason": key(fsx_domain::items::MAX_REASON)}),
        // A vehicle registered or changed.
        json!({"vehicleId": key(MAX_TOKEN), "plate": "8".repeat(fsx_domain::vehicles::PLATE_LEN),
               "vin": "V".repeat(fsx_domain::vehicles::VIN_LEN), "model": model(),
               "owner": key(MAX_TOKEN), "class": model(),
               "stored": format!("garage:{}", model()), "keys": holders}),
        // A move, pay, charge, group move or invoice: their fields beyond the
        // base ones (`characterId`, `groupId`, `amount`, `currency`,
        // `ledgerId`, `status`). An extension: in the base union with the
        // widest vehicle result they would pass the wire limit, though no
        // result carries both.
        json!({"kind": key(fsx_domain::money::MAX_KIND), "from": key(fsx_domain::money::MAX_KIND),
               "to": key(fsx_domain::money::MAX_KIND), "toGroup": key(MAX_GROUP_ID),
               "direction": "withdraw", "invoiceId": format!("inv{MAX_DECIMAL}"),
               "toCharacterId": key(MAX_TOKEN), "fromGroup": key(MAX_GROUP_ID),
               "reason": key(fsx_domain::money::MAX_REASON),
               "fromResource": key(MAX_TOKEN), "fromLabel": widest_label()}),
        // A session state, data write or ban change: far narrower than the
        // extensions, listed so the floor provably covers it.
        json!({"dead": true, "lastStand": true, "updatedAt": MAX_DECIMAL.to_string(),
               "banId": format!("ban_{}", "f".repeat(16)), "until": MAX_DECIMAL.to_string(),
               "revokedAt": MAX_DECIMAL.to_string()}),
    ];
    extensions
        .into_iter()
        .map(recent_with)
        .max_by_key(|page| {
            response_value(page.clone())
                .map(|v| v.to_string().len())
                .unwrap_or(0)
        })
        .expect("six extensions")
}

fn recent_with(extension: serde_json::Value) -> Response {
    let op = OperationId::parse(&format!("op.{}.{}", "f".repeat(32), "f".repeat(32)))
        .expect("an operation ID");
    let amount = MAX_AMOUNT.to_string();
    let slot = json!({"slot": BAG_SLOTS, "itemId": key(MAX_KEY), "quantity": MAX_STACK});
    // Every durable command's result fields at their bounds, together. An
    // item use reports every status it changes: at most all of them.
    let mut result = json!({
        "characterId": key(MAX_TOKEN), "slot": MAX_SLOTS, "groupId": key(MAX_GROUP_ID),
        "grade": 255, "removed": true, "amount": amount, "currency": "XXX",
        "ledgerId": format!("sale{MAX_DECIMAL}"), "offerId": key(MAX_TOKEN),
        "offerVersion": MAX_WIRE_INT, "itemId": key(MAX_KEY), "quantity": MAX_WIRE_INT,
        "total": amount, "version": MAX_DECIMAL.to_string(), "slots": [slot.clone(), slot],
        "consumed": MAX_WIRE_INT, "statusId": key(MAX_KEY), "value": MAX_WIRE_INT,
        "asOf": MAX_DECIMAL.to_string(), "status": widest_statuses(|_| json!(MAX_WIRE_INT)),
    });
    if let (Some(r), serde_json::Value::Object(ext)) = (result.as_object_mut(), extension) {
        r.extend(ext);
    }
    let receipt = Receipt {
        operation: op,
        sequence: Sequence::new(MAX_DECIMAL).expect("a sequence"),
        status: Status::Committed,
        reason: Some(fsx_types::ReceiptReason::RecipientUnavailable),
        result: Some(result),
    };
    Response::Page {
        items: vec![receipt; RECENT_PAGE],
        next: Some(format!("v1-{MAX_DECIMAL}-{}", "f".repeat(16))),
    }
}

fn inventory() -> Response {
    let stack = |n: usize| StackView {
        slot: ContainerSlot::new(BAG_SLOTS - n as u32).expect("a slot"),
        item: ItemId::parse(&key(MAX_KEY)).expect("an item ID"),
        label: wide(MAX_LABEL_CHARS),
        quantity: MAX_WIRE_INT,
        instance: Some((
            fsx_domain::items::ItemInstanceId::parse(&minted()).expect("an instance ID"),
            fsx_domain::items::Metadata::new(widest_metadata()).expect("metadata"),
        )),
    };
    Response::Inventory {
        version: ContainerVersion::new(MAX_DECIMAL).expect("a version"),
        items: (0..BAG_PAGE).map(stack).collect(),
        next: Some(format!("v1-{MAX_DECIMAL}-{BAG_SLOTS}-{}", "f".repeat(16))),
    }
}

/// Metadata of exactly the largest canonical size.
fn widest_metadata() -> serde_json::Value {
    // `{"k":"…"}` is 8 bytes around its text.
    let m = json!({"k": "x".repeat(fsx_domain::items::MAX_METADATA_BYTES - 8)});
    debug_assert_eq!(m.to_string().len(), fsx_domain::items::MAX_METADATA_BYTES);
    m
}

/// A page of vehicles, every field at its bound with the largest props.
fn vehicles() -> Response {
    use fsx_domain::vehicles::{
        Keys, Model, Plate, Props, Stored, Vehicle, VehicleClass, VehicleId, VehicleVersion, Vin,
    };
    // `{"p":"…"}` is 8 bytes around its text.
    let props = Props::new(json!({"p": "x".repeat(fsx_domain::vehicles::MAX_PROPS_BYTES - 8)}))
        .expect("props");
    let one = |n: usize| Vehicle {
        id: VehicleId::parse(&format!("{}{n:02}", key(MAX_TOKEN - 2))).expect("a vehicle ID"),
        model: Model::parse(&key(fsx_domain::vehicles::MAX_KEY)).expect("a model"),
        plate: Plate::parse(&"8".repeat(fsx_domain::vehicles::PLATE_LEN)).expect("a plate"),
        vin: Vin::parse(&"V".repeat(fsx_domain::vehicles::VIN_LEN)).expect("a VIN"),
        owner: fsx_domain::vehicles::VehicleOwner::Character(
            CharacterId::parse(&key(MAX_TOKEN)).expect("an owner"),
        ),
        keys: Keys::new(
            (0..fsx_domain::vehicles::MAX_KEYS)
                .map(|k| {
                    CharacterId::parse(&format!("{}{k:02}", key(MAX_TOKEN - 2))).expect("a key")
                })
                .collect(),
        )
        .expect("keys"),
        stored: Stored::parse(&format!("garage:{}", key(fsx_domain::vehicles::MAX_KEY)))
            .expect("a garage"),
        class: VehicleClass::parse(&key(fsx_domain::vehicles::MAX_KEY)).expect("a class"),
        props: props.clone(),
        version: VehicleVersion::new(MAX_DECIMAL).expect("a version"),
    };
    Response::Vehicles {
        items: (0..fsx_core::vehicles::PAGE as usize).map(one).collect(),
        next: Some(format!("k1-{}-{}", key(MAX_TOKEN), "f".repeat(16))),
    }
}

fn groups() -> Response {
    use fsx_domain::groups::{GroupType, MAX_TYPE};
    let label = || Label::parse(&wide(fsx_domain::groups::MAX_LABEL_CHARS)).expect("a label");
    // Every membership of its own type, each its type's primary; the
    // first is the job.
    let kind = |n: usize| {
        if n == 0 {
            GroupType::job()
        } else {
            GroupType::parse(&format!("{}{n:02}", key(MAX_TYPE - 2))).expect("a type")
        }
    };
    let memberships: Vec<Membership> = (0..MAX_MEMBERSHIPS)
        .map(|n| Membership {
            group: GroupId::parse(&format!("{}{n:02}", key(MAX_GROUP_ID - 2))).expect("a group ID"),
            grade: Grade::new(255).expect("a grade"),
            label: label(),
            grade_label: label(),
            kind: kind(n),
            manager_min_grade: Grade::new(0).ok(),
            default_duty: true,
        })
        .collect();
    let primaries = memberships
        .iter()
        .map(|m| (m.kind.clone(), m.group.clone()))
        .collect();
    Response::Groups {
        view: GroupView {
            duty: true,
            state: GroupState {
                memberships,
                primaries,
            },
        },
        rev: MAX_DECIMAL,
    }
}
