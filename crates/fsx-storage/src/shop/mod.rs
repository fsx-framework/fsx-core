// SPDX-License-Identifier: GPL-3.0-only
//! The shop checkout in SQLite.
//!
//! `shop.purchase` follows the receipt algorithm of `identity.rs`: receipt
//! lookup first (a cancelled key stays cancelled, an identical tuple returns
//! the stored receipt, a different tuple is `ID_CONFLICT`), then the era
//! check, then the steps against rows read inside the transaction. A business
//! refusal records one declined receipt and nothing else. A sale writes, in
//! one transaction: the receipt and its audit event under one new sequence, a
//! keyed ledger transaction `sale<sequence>` with the buyer's debit and the
//! merchant's credit, both stack changes with one version step per container,
//! one stock movement from the merchant's stock to the buyer's bag under the
//! operation key, and the `sales` row linking them. It commits once; any
//! unexpected row count is an integrity fault.

pub mod catalog;
pub mod reconcile;
pub mod stock;

use crate::cached::Cached;
use crate::economy::{Line, character_wallet, merchant_wallet, peek_sequence, post, signed};
use crate::identity::{
    Entry, SqliteStorage, commit, expect_one, find, integrity, outside_era, receipt, record,
};
use crate::inventory::{Movement, advance, insert_movement, item_spec, load_bag, load_contents};
use crate::tx::Transaction;
use fsx_core::outcome::{Answer, Fault, Refusal, Status};
use fsx_core::storage::{Actor, Scope};
use fsx_domain::economy::Currency;
use fsx_domain::groups::{Grade, GroupId};
use fsx_domain::inventory::{ContainerLimits, ContainerVersion, Contents, ItemId};
use fsx_domain::shop::{
    Access, MerchantId, OfferId, OfferVersion, PURCHASE_VERSION, Purchase, Requirement, Sides,
    Terms, plan_purchase,
};
use fsx_types::{Amount, EraId, ErrorCode, Quantity, ReceiptReason};
use rusqlite::{Connection, OptionalExtension, params};

/// The ledger ID of the sale created under durable `sequence`.
pub fn sale_id(sequence: i64) -> String {
    format!("sale{sequence}")
}

/// The reason recorded on every sale's ledger transaction.
pub const SALE_REASON: &str = "sale";

fn corrupt(what: &str) -> Fault {
    Fault::Integrity(format!("stored shop data has an invalid {what}"))
}

fn disabled() -> Refusal {
    Refusal::new(ErrorCode::Unsupported, "the shop is not enabled")
}

/// One stored offer row as raw columns.
type OfferRow = (
    String,
    i64,
    String,
    String,
    i64,
    String,
    i64,
    String,
    Option<String>,
    Option<i64>,
    i64,
);

const OFFER_COLUMNS: &str = "o.offer_id, o.version, o.merchant_id, o.item_id, o.unit_price, \
     o.currency, o.max_quantity, o.access, o.group_id, o.min_grade, o.on_duty";

fn offer_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OfferRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
    ))
}

/// Validate stored offer columns into terms.
fn terms_of(row: OfferRow) -> Result<Terms, Fault> {
    let (id, version, merchant, item, price, currency, cap, access, group, grade, duty) = row;
    let requirement = match (group, grade) {
        (None, None) if duty == 0 => None,
        (Some(g), Some(n)) => Some(Requirement {
            group: GroupId::parse(&g).map_err(|_| corrupt("offer group"))?,
            min_grade: u32::try_from(n)
                .ok()
                .and_then(|n| Grade::new(n).ok())
                .ok_or_else(|| corrupt("offer grade"))?,
            on_duty: duty == 1,
        }),
        _ => return Err(corrupt("offer policy")),
    };
    Ok(Terms {
        id: OfferId::parse(&id).map_err(|_| corrupt("offer ID"))?,
        version: u32::try_from(version)
            .ok()
            .and_then(|v| OfferVersion::new(v).ok())
            .ok_or_else(|| corrupt("offer version"))?,
        merchant: MerchantId::parse(&merchant).map_err(|_| corrupt("merchant"))?,
        item: ItemId::parse(&item).map_err(|_| corrupt("offer item"))?,
        unit_price: u64::try_from(price)
            .ok()
            .and_then(|p| Amount::new(p).ok())
            .ok_or_else(|| corrupt("unit price"))?,
        currency: Currency::parse(&currency).map_err(|_| corrupt("offer currency"))?,
        max_quantity: u32::try_from(cap)
            .ok()
            .and_then(|c| Quantity::new(c).ok())
            .ok_or_else(|| corrupt("per-order cap"))?,
        access: Access::parse(&access).map_err(|_| corrupt("offer access"))?,
        requirement,
    })
}

/// The active version of `offer`, if the offer is active.
pub(crate) fn active_offer(conn: &Connection, offer: &OfferId) -> Result<Option<Terms>, Fault> {
    let row = conn
        .query_row_cached(
            &format!(
                "SELECT {OFFER_COLUMNS} FROM active_offers a \
                 JOIN offers o ON o.offer_id = a.offer_id AND o.version = a.version \
                 WHERE a.offer_id = ?1"
            ),
            [offer.as_str()],
            offer_row,
        )
        .optional()
        .map_err(integrity)?;
    row.map(terms_of).transpose()
}

/// Every stored version of `offer`, ascending.
pub(crate) fn offer_versions(conn: &Connection, offer: &str) -> Result<Vec<Terms>, Fault> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {OFFER_COLUMNS} FROM offers o WHERE o.offer_id = ?1 ORDER BY o.version"
        ))
        .map_err(integrity)?;
    let rows = stmt
        .query_map([offer], offer_row)
        .map_err(integrity)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(integrity)?;
    rows.into_iter().map(terms_of).collect()
}

/// A merchant's stock container as read inside a transaction.
pub(crate) struct Stock {
    pub(crate) id: i64,
    pub(crate) version: ContainerVersion,
    pub(crate) contents: Contents,
}

/// The stock container of `merchant`, with every stack.
pub(crate) fn load_stock(conn: &Connection, merchant: &MerchantId) -> Result<Option<Stock>, Fault> {
    let row: Option<(i64, i64, u32, u32)> = conn
        .query_row_cached(
            "SELECT container_id, version, slot_limit, mass_limit_g FROM containers \
             WHERE kind = 'stock' AND merchant_id = ?1",
            [merchant.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(integrity)?;
    let Some((id, version, slots, mass)) = row else {
        return Ok(None);
    };
    let limits = ContainerLimits::new(slots, mass).map_err(|_| corrupt("stock limit"))?;
    let version = u64::try_from(version)
        .ok()
        .and_then(|v| ContainerVersion::new(v).ok())
        .ok_or_else(|| corrupt("stock version"))?;
    Ok(Some(Stock {
        id,
        version,
        contents: load_contents(conn, id, limits)?,
    }))
}

/// `shop.offer`: the active terms of `offer`. Writes nothing.
pub(crate) fn offer(
    s: &mut SqliteStorage,
    offer: &OfferId,
) -> Result<Result<Option<Terms>, Refusal>, Fault> {
    if !s.modules().shop {
        return Ok(Err(disabled()));
    }
    Ok(Ok(active_offer(s.connection(), offer)?))
}

fn purchase_entry<'a>(
    intent: &'a str,
    subject: &'a str,
    status: Status,
    reason: Option<ReceiptReason>,
    result: Option<&'a str>,
) -> Entry<'a> {
    Entry {
        command: "shop.purchase",
        version: PURCHASE_VERSION,
        intent: Some(intent),
        status,
        reason,
        result,
        subject: Some(subject),
    }
}

/// Durable `shop.purchase` by the ready character in `scope`. `duty` is the
/// group the buyer is on duty for, from the executor's live view.
pub(crate) fn purchase(
    s: &mut SqliteStorage,
    scope: &Scope,
    era: &EraId,
    input: &Purchase,
    duty: Option<&GroupId>,
    now: i64,
) -> Result<Answer, Fault> {
    let modules = s.modules();
    let Some(settings) = s.economy() else {
        return Ok(Err(disabled()));
    };
    if !modules.shop || !modules.inventory {
        return Ok(Err(disabled()));
    }
    let intent = input.intent();
    let low = s.low_space();
    let tx = match s.begin()? {
        Ok(tx) => tx,
        Err(r) => return Ok(Err(r)),
    };
    // Receipt first: a cancelled key stays cancelled; an identical tuple
    // returns the stored outcome; a different tuple is a conflict.
    if let Some(row) = find(&tx, scope)? {
        if row.status == "cancelled" || row.intent.as_deref() == Some(intent.as_str()) {
            return Ok(Ok(receipt(&scope.operation, &row)?));
        }
        return Ok(Err(Refusal::new(
            ErrorCode::IdConflict,
            "operation ID reused with different input",
        )));
    }
    if scope.operation.era() != *era {
        return Ok(Err(outside_era()));
    }
    if let Some(r) = low {
        return Ok(Err(r));
    }
    let Actor::Character(buyer) = &scope.actor else {
        return Err(Fault::Integrity(
            "shop.purchase without a ready character".into(),
        ));
    };
    let active = active_offer(&tx, &input.offer)?;
    let grade = match active.as_ref().and_then(|t| t.requirement.as_ref()) {
        Some(r) => crate::groups::grade_of(&tx, buyer.as_str(), &r.group)?,
        None => None,
    };
    let decided = match input.check_terms(active.as_ref(), grade, duty) {
        Err(reason) => Err(reason),
        Ok(terms) => checkout(
            &tx,
            buyer,
            terms,
            input,
            settings.currency,
            settings.default_kind(),
        )?,
    };
    let row = match decided {
        Err(reason) => record(
            &tx,
            scope,
            era,
            &purchase_entry(
                &intent,
                buyer.as_str(),
                Status::Declined,
                Some(reason),
                None,
            ),
            now,
        )?,
        Ok(sale) => {
            let sequence = peek_sequence(&tx)?;
            let ledger = sale_id(sequence);
            let result = serde_json::json!({
                "offerId": input.offer.as_str(),
                "offerVersion": input.version.get(),
                "itemId": sale.terms.item.as_str(),
                "quantity": input.quantity.get(),
                "total": sale.plan.total.to_string(),
                "currency": sale.plan.currency.as_str(),
                "ledgerId": ledger,
            })
            .to_string();
            let row = record(
                &tx,
                scope,
                era,
                &purchase_entry(
                    &intent,
                    buyer.as_str(),
                    Status::Committed,
                    None,
                    Some(&result),
                ),
                now,
            )?;
            if row.sequence != sequence {
                return Err(Fault::Integrity(
                    "sequence moved inside a transaction".into(),
                ));
            }
            apply_sale(&tx, &sale, &ledger, &row, input, buyer.as_str(), now)?;
            row
        }
    };
    commit(tx)?;
    Ok(Ok(receipt(&scope.operation, &row)?))
}

/// Everything a sale changes, read and planned inside the transaction.
struct Sale {
    terms: Terms,
    plan: fsx_domain::shop::PurchasePlan,
    buyer_wallet: i64,
    merchant_wallet: i64,
    /// The buyer's bag: container and version read.
    bag: (i64, ContainerVersion),
    stock: Stock,
}

/// Steps 2 and 3: derive both wallets and containers, require distinct owners
/// and matching currency, then plan. A missing internal record is an
/// integrity fault.
fn checkout(
    tx: &Transaction<'_>,
    buyer: &fsx_types::CharacterId,
    terms: &Terms,
    input: &Purchase,
    currency: Currency,
    kind: fsx_domain::money::AccountKind,
) -> Result<Result<Sale, ReceiptReason>, Fault> {
    if terms.currency != currency {
        return Err(Fault::Integrity(
            "an active offer is not in the configured currency".into(),
        ));
    }
    let payer = character_wallet(tx, buyer, currency, kind)?;
    let merchant = merchant_wallet(tx, &terms.merchant, currency)?
        .ok_or_else(|| Fault::Integrity("an offered merchant has no wallet".into()))?;
    let stock = load_stock(tx, &terms.merchant)?
        .ok_or_else(|| Fault::Integrity("an offered merchant has no stock container".into()))?;
    let bag = load_bag(tx, buyer)?
        .ok_or_else(|| Fault::Integrity("a ready character has no bag".into()))?;
    let spec = item_spec(tx, &terms.item)?
        .ok_or_else(|| Fault::Integrity("an offered item is not defined".into()))?;
    if payer.as_ref().is_some_and(|p| p.id == merchant.id) || bag.id == stock.id {
        return Err(Fault::Integrity(
            "buyer and merchant share a wallet or container".into(),
        ));
    }
    let sides = Sides {
        buyer: payer.as_ref().map(|w| &w.state),
        merchant: &merchant.state,
        spec,
        stock: &stock.contents,
        bag: &bag.contents,
    };
    let plan = match plan_purchase(terms, input.quantity, &sides)
        .map_err(|m| Fault::Integrity(format!("checkout: {}", m.0)))?
    {
        Ok(plan) => plan,
        Err(reason) => return Ok(Err(reason)),
    };
    // Re-validate both containers after the plan before writing anything.
    stock
        .contents
        .after(&plan.stock, spec)
        .map_err(|c| Fault::Integrity(format!("planned stock: {}", c.0)))?;
    bag.contents
        .after(&plan.bag, spec)
        .map_err(|c| Fault::Integrity(format!("planned bag: {}", c.0)))?;
    let buyer_wallet = payer
        .map(|w| w.id)
        .ok_or_else(|| Fault::Integrity("a funded plan without a buyer wallet".into()))?;
    Ok(Ok(Sale {
        terms: terms.clone(),
        plan,
        buyer_wallet,
        merchant_wallet: merchant.id,
        bag: (bag.id, bag.version),
        stock,
    }))
}

/// Step 4: the balanced postings, both stack changes and version steps, the
/// movement and the sale link, after the committed receipt.
fn apply_sale(
    tx: &Transaction<'_>,
    sale: &Sale,
    ledger: &str,
    row: &crate::identity::Row,
    input: &Purchase,
    buyer: &str,
    now: i64,
) -> Result<(), Fault> {
    let plan = &sale.plan;
    expect_one(tx.execute_cached(
        "INSERT INTO ledger_transactions \
         (ledger_id, sequence, key_id, grant_key, code, reason, currency, created_at) \
         VALUES (?1, ?2, ?3, NULL, 'transfer', ?4, ?5, ?6)",
        params![
            ledger,
            row.sequence,
            row.key_id,
            SALE_REASON,
            plan.currency.as_str(),
            now
        ],
    ))?;
    post(
        tx,
        ledger,
        &[
            Line {
                wallet: sale.buyer_wallet,
                before: signed(plan.buyer_before)?,
                after: signed(plan.buyer_after)?,
            },
            Line {
                wallet: sale.merchant_wallet,
                before: signed(plan.merchant_before)?,
                after: signed(plan.merchant_after)?,
            },
        ],
    )?;
    let (bag_id, bag_version) = sale.bag;
    crate::inventory::write_changes(tx, sale.stock.id, &plan.stock)?;
    crate::inventory::write_changes(tx, bag_id, &plan.bag)?;
    advance(tx, sale.stock.id, sale.stock.version)?;
    advance(tx, bag_id, bag_version)?;
    let movement = insert_movement(
        tx,
        &Movement {
            key_id: row.key_id,
            item: &sale.terms.item,
            quantity: input.quantity.get(),
            source: Some(sale.stock.id),
            destination: Some(bag_id),
            reason: None,
            grant_key: None,
            instances: &[],
        },
    )?;
    let total = i64::try_from(plan.total.get()).map_err(|_| corrupt("total"))?;
    expect_one(tx.execute_cached(
        "INSERT INTO sales (ledger_id, key_id, movement_id, offer_id, offer_version, \
         merchant_id, buyer_id, quantity, total, sold_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            ledger,
            row.key_id,
            movement,
            input.offer.as_str(),
            input.version.get(),
            sale.terms.merchant.as_str(),
            buyer,
            input.quantity.get(),
            total,
            now
        ],
    ))?;
    Ok(())
}
