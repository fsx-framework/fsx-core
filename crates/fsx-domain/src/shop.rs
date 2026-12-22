// SPDX-License-Identifier: GPL-3.0-only
//! The shop: merchants, versioned offers and the purchase plan.
//!
//! An offer is an immutable ID and version pair that binds its merchant,
//! item, unit price, currency, per-order cap and optional group policy. A
//! purchase names the version the player confirmed. The checkout runs the
//! steps in order: changed terms, cap and policy first; then funds and
//! merchant headroom with checked arithmetic; then stock removal in ascending
//! slot order and placement into the bag (partial stacks, then empty slots,
//! then the final mass). The first applicable business refusal wins; a plan
//! is whole or refused.

use crate::economy::{Currency, WalletState};
use crate::groups::{Grade, GroupId};
use crate::inventory::{Change, Contents, ItemId, ItemSpec, Note};
use fsx_types::{Amount, Balance, MAX_WIRE_INT, Quantity, ReceiptReason};
use std::fmt;

/// Command schema versions recorded in receipts.
pub const PURCHASE_VERSION: &str = "1.0";
pub const STOCK_VERSION: &str = "1.0";
/// Most units one operator stock grant may place: a full 64-slot container
/// of 100-unit stacks.
pub const MAX_STOCK_GRANT: u32 = 6_400;

/// Why a shop input or definition was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Key,
    Version,
    Price,
    Cap,
    Access,
    StockQuantity,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Key => {
                "catalog key must be 1-48 lowercase letters, digits, dots, underscores or hyphens, starting with a letter"
            }
            InputError::Version => "offer version must be an integer from 1 to 2147483647",
            InputError::Price => {
                "unit_price must be a canonical decimal string from 1 to 9000000000000 minor units"
            }
            InputError::Cap => "max_quantity must be from 1 to 100",
            InputError::Access => "access must be remote",
            InputError::StockQuantity => "stock quantity must be from 1 to 6400",
        })
    }
}

impl std::error::Error for InputError {}

/// 1–48 lowercase ASCII letters, digits, dots, underscores or hyphens,
/// starting with a letter.
fn catalog_key(text: &str) -> bool {
    let b = text.as_bytes();
    !b.is_empty()
        && b.len() <= 48
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
}

macro_rules! key_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Result<$name, InputError> {
                if catalog_key(text) {
                    Ok($name(text.to_owned()))
                } else {
                    Err(InputError::Key)
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0)
            }
        }
    };
}

key_type!(
    /// A merchant's catalog key. The merchant owns one stock container and
    /// one settlement wallet per currency.
    MerchantId
);
key_type!(
    /// An offer's catalog key. Stable across versions.
    OfferId
);

/// A positive catalog version: a bounded JSON integer on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OfferVersion(u32);

impl OfferVersion {
    pub fn new(n: u32) -> Result<OfferVersion, InputError> {
        if (1..=MAX_WIRE_INT).contains(&n) {
            Ok(OfferVersion(n))
        } else {
            Err(InputError::Version)
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for OfferVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Where an offer can be bought. The reference shop is remote only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    Remote,
}

impl Access {
    pub fn parse(text: &str) -> Result<Access, InputError> {
        match text {
            "remote" => Ok(Access::Remote),
            _ => Err(InputError::Access),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Access::Remote => "remote",
        }
    }
}

/// An optional group policy on an offer: a membership of `group` at
/// `min_grade` or above, and, with `on_duty`, that group as the buyer's
/// primary with duty on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Requirement {
    pub group: GroupId,
    pub min_grade: Grade,
    pub on_duty: bool,
}

impl Requirement {
    /// Whether a buyer with `grade` in the group (none if not a member) and
    /// on duty for `duty` (the primary group when duty is on) qualifies.
    pub fn admits(&self, grade: Option<Grade>, duty: Option<&GroupId>) -> bool {
        grade.is_some_and(|g| g >= self.min_grade) && (!self.on_duty || duty == Some(&self.group))
    }
}

/// The immutable terms of one offer version.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Terms {
    pub id: OfferId,
    pub version: OfferVersion,
    pub merchant: MerchantId,
    pub item: ItemId,
    pub unit_price: Amount,
    pub currency: Currency,
    pub max_quantity: Quantity,
    pub access: Access,
    pub requirement: Option<Requirement>,
}

/// A configured merchant: its stock container's fixed limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MerchantDef {
    pub id: MerchantId,
    pub limits: crate::inventory::ContainerLimits,
}

/// The configured shop: merchants and the active version of each offer,
/// both sorted by key with unique keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShopCatalog {
    pub merchants: Vec<MerchantDef>,
    pub offers: Vec<Terms>,
}

/// Validated `shop.purchase` input. The buyer, payer and destination are
/// never part of it: the core derives them from the current actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Purchase {
    pub offer: OfferId,
    pub version: OfferVersion,
    pub quantity: Quantity,
}

impl Purchase {
    /// The canonical tuple compared for receipt equality:
    /// `["shop.purchase","1.0",offerId,offerVersion,quantity]`. Keys are
    /// catalog keys, so no escaping is needed.
    pub fn intent(&self) -> String {
        format!(
            "[\"shop.purchase\",\"{PURCHASE_VERSION}\",\"{}\",{},{}]",
            self.offer.as_str(),
            self.version.get(),
            self.quantity.get()
        )
    }

    /// Step 1: the active version, the per-order cap and the group policy, in
    /// that order. `active` is the offer's current version, if any; `grade`
    /// the buyer's grade in the required group; `duty` the group the buyer is
    /// on duty for.
    pub fn check_terms<'a>(
        &self,
        active: Option<&'a Terms>,
        grade: Option<Grade>,
        duty: Option<&GroupId>,
    ) -> Result<&'a Terms, ReceiptReason> {
        let terms = active
            .filter(|t| t.id == self.offer && t.version == self.version)
            .ok_or(ReceiptReason::OfferChanged)?;
        if self.quantity > terms.max_quantity {
            return Err(ReceiptReason::LimitExceeded);
        }
        if let Some(r) = &terms.requirement
            && !r.admits(grade, duty)
        {
            return Err(ReceiptReason::PolicyDenied);
        }
        Ok(terms)
    }
}

/// The two sides of a checkout as read inside the transaction.
#[derive(Clone, Copy, Debug)]
pub struct Sides<'a> {
    /// The buyer's wallet in the offer's currency; none holds nothing.
    pub buyer: Option<&'a WalletState>,
    pub merchant: &'a WalletState,
    /// The item's current definition.
    pub spec: ItemSpec,
    pub stock: &'a Contents,
    pub bag: &'a Contents,
}

/// The whole change of one purchase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurchasePlan {
    pub total: Amount,
    pub currency: Currency,
    pub buyer_before: Balance,
    pub buyer_after: Balance,
    pub merchant_before: Balance,
    pub merchant_after: Balance,
    /// Stock slots, ascending.
    pub stock: Vec<Change>,
    /// Bag slots, ascending.
    pub bag: Vec<Change>,
}

/// Why a checkout cannot be planned because stored records disagree: an
/// integrity problem, never a business refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mismatch(pub &'static str);

/// Steps 2 and 3 for terms that passed [`Purchase::check_terms`]. The outer
/// error is an integrity mismatch; the inner one the first business refusal:
/// insufficient funds, merchant headroom or an order total above the amount
/// limit (`LIMIT_EXCEEDED`), then `OUT_OF_STOCK`, then `NO_CAPACITY`.
pub fn plan_purchase(
    terms: &Terms,
    quantity: Quantity,
    sides: &Sides<'_>,
) -> Result<Result<PurchasePlan, ReceiptReason>, Mismatch> {
    if sides.merchant.currency != terms.currency
        || sides.buyer.is_some_and(|b| b.currency != terms.currency)
    {
        return Err(Mismatch("wallet currency differs from the offer"));
    }
    let total = match u64::from(quantity.get())
        .checked_mul(terms.unit_price.get())
        .and_then(|t| Amount::new(t).ok())
    {
        Some(t) => t,
        None => return Ok(Err(ReceiptReason::LimitExceeded)),
    };
    let Some(buyer) = sides.buyer else {
        return Ok(Err(ReceiptReason::InsufficientFunds));
    };
    let Some(buyer_after) = buyer
        .balance
        .get()
        .checked_sub(total.get())
        .and_then(|b| Balance::new(b).ok())
    else {
        return Ok(Err(ReceiptReason::InsufficientFunds));
    };
    let Some(merchant_after) = sides
        .merchant
        .balance
        .get()
        .checked_add(total.get())
        .and_then(|b| Balance::new(b).ok())
    else {
        return Ok(Err(ReceiptReason::LimitExceeded));
    };
    let stock = match sides.stock.remove(&terms.item, quantity.get()) {
        Ok(c) => c,
        Err(reason) => return Ok(Err(reason)),
    };
    let bag = match sides.bag.place(&terms.item, sides.spec, quantity.get()) {
        Ok(c) => c,
        Err(reason) => return Ok(Err(reason)),
    };
    Ok(Ok(PurchasePlan {
        total,
        currency: terms.currency,
        buyer_before: buyer.balance,
        buyer_after,
        merchant_before: sides.merchant.balance,
        merchant_after,
        stock,
        bag,
    }))
}

/// Validated operator stocking: `quantity` units of `item` into a
/// merchant's stock, for an explicit reason. Merchant, item and reason form
/// its stable grant key, so repeating it stocks nothing more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StockGrant {
    pub merchant: MerchantId,
    pub item: ItemId,
    quantity: u32,
    pub note: Note,
}

impl StockGrant {
    pub fn new(
        merchant: MerchantId,
        item: ItemId,
        quantity: u32,
        note: Note,
    ) -> Result<StockGrant, InputError> {
        if !(1..=MAX_STOCK_GRANT).contains(&quantity) {
            return Err(InputError::StockQuantity);
        }
        Ok(StockGrant {
            merchant,
            item,
            quantity,
            note,
        })
    }

    pub const fn quantity(&self) -> u32 {
        self.quantity
    }

    /// The canonical tuple: command, schema version, merchant, item,
    /// quantity, reason.
    pub fn intent(&self) -> String {
        let mut note = String::with_capacity(self.note.as_str().len() + 2);
        note.push('"');
        for c in self.note.as_str().chars() {
            match c {
                '"' => note.push_str("\\\""),
                '\\' => note.push_str("\\\\"),
                c => note.push(c),
            }
        }
        note.push('"');
        format!(
            "[\"shop.stock\",\"{STOCK_VERSION}\",\"{}\",\"{}\",{},{note}]",
            self.merchant.as_str(),
            self.item.as_str(),
            self.quantity
        )
    }
}
