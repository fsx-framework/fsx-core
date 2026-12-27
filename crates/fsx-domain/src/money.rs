// SPDX-License-Identifier: GPL-3.0-only
//! Money beyond the one wallet: account kinds, moves between them, budgeted
//! pay and charges, group accounts, payroll and invoices.
//!
//! Every holder (a character or a group) has one wallet per configured
//! account kind, all in the one configured currency. A kind may allow a
//! negative balance down to its floor; the default kind never does, so the
//! `balance` field keeps its meaning. Plans here take stored balances as
//! signed minor units and return the balances after, or the first business
//! refusal. Every computation is checked.

use crate::groups::{Grade, GroupId, Label};
use fsx_types::{Amount, CharacterId, MAX_AMOUNT, ReceiptReason, ResourceName};
use std::fmt;

/// Command schema versions for receipt equality.
pub const MOVE_VERSION: &str = "1.0";
pub const PAY_VERSION: &str = "1.0";
pub const CHARGE_VERSION: &str = "1.0";
pub const GROUP_MOVE_VERSION: &str = "1.0";
pub const INVOICE_VERSION: &str = "1.0";
/// `invoice.createAny` and `invoice.cancelAny`.
pub const RESOURCE_INVOICE_VERSION: &str = "1.0";
/// Longest `fromLabel` of a resource-issued invoice, in characters.
pub const MAX_INVOICE_LABEL: usize = 64;
pub const PAYROLL_VERSION: &str = "1.0";
/// `money.transfer` naming a kind other than the default.
pub const TRANSFER_KIND_VERSION: &str = "1.1";

/// At most this many kinds per holder.
pub const MAX_KINDS: usize = 6;
/// Longest account kind ID.
pub const MAX_KIND: usize = 32;
/// Longest money reason.
pub const MAX_REASON: usize = 48;
/// Open invoices one character may hold as recipient.
pub const MAX_OPEN_INVOICES: u32 = 50;
/// A stored character or group balance: at most this, at least its
/// negation.
pub const WALLET_MAX: i64 = MAX_AMOUNT as i64;
/// The rolling window of `pay_per_hour`, in seconds.
pub const BUDGET_WINDOW_SECS: i64 = 3_600;
/// The ledger reason of a payroll payment.
pub const PAYROLL_REASON: &str = "payroll";
/// Payroll interval bounds in minutes, and the default.
pub const PAYROLL_MINUTES: std::ops::RangeInclusive<u32> = 5..=120;
pub const DEFAULT_PAYROLL_MINUTES: u32 = 15;

/// Why a money input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoneyError {
    Kind,
    Kinds,
    Default,
    Cash,
    Floor,
    Reason,
    SameKind,
    Invoice,
    Direction,
    Label,
}

impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MoneyError::Kind => {
                "an account kind is 1 to 32 characters of a-z, 0-9 or _, starting with a letter"
            }
            MoneyError::Kinds => "there are 1 to 6 account kinds, each defined once",
            MoneyError::Default => {
                "the default account must be a defined kind that does not allow a negative balance"
            }
            MoneyError::Cash => "at most one account kind is cash",
            MoneyError::Floor => "a floor is a negative decimal string down to -9000000000000",
            MoneyError::Reason => "reason must be 1 to 48 characters of a-z, 0-9, ., _ or -",
            MoneyError::SameKind => "from and to must be different kinds",
            MoneyError::Invoice => "invoiceId is not valid",
            MoneyError::Direction => "direction must be deposit or withdraw",
            MoneyError::Label => {
                "fromLabel must be 1 to 64 printable characters, without quotes or backslashes"
            }
        })
    }
}

impl std::error::Error for MoneyError {}

/// An account kind ID such as `bank` or `cash`. Fixed-size, so it is
/// `Copy` and settings holding it stay `Copy`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountKind {
    // Zero-padded: a shorter ID sorts first, as text does.
    bytes: [u8; MAX_KIND],
    len: u8,
}

impl AccountKind {
    pub fn parse(text: &str) -> Result<AccountKind, MoneyError> {
        let b = text.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= MAX_KIND
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_');
        if !ok {
            return Err(MoneyError::Kind);
        }
        let mut bytes = [0u8; MAX_KIND];
        bytes[..b.len()].copy_from_slice(b);
        Ok(AccountKind {
            bytes,
            len: b.len() as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        // Validated ASCII, so this never falls back.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("?")
    }
}

impl fmt::Display for AccountKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for AccountKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AccountKind({})", self.as_str())
    }
}

/// A negative floor (`"-1"` to `"-9000000000000"`) as signed minor units.
pub fn parse_floor(text: &str) -> Result<i64, MoneyError> {
    let digits = text.strip_prefix('-').ok_or(MoneyError::Floor)?;
    let n = fsx_types::num::parse_decimal("floor", digits, MAX_AMOUNT)
        .map_err(|_| MoneyError::Floor)?;
    if n == 0 {
        return Err(MoneyError::Floor);
    }
    // n <= MAX_AMOUNT, well inside i64.
    Ok(-(n as i64))
}

/// One configured account kind (`[economy.accounts.<kind>]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindDef {
    pub id: AccountKind,
    pub label: Label,
    /// `money.transfer` may move it between characters.
    pub transferable: bool,
    /// Handed over in person; the resource checks presence.
    pub cash: bool,
    /// The lowest balance: 0, or negative when the kind allows it.
    pub floor: i64,
}

/// The configured kinds and the default one, ordered by ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kinds {
    defs: Vec<KindDef>,
    default: AccountKind,
}

impl Kinds {
    /// 1 to 6 distinct kinds, at most one cash, and a default among them
    /// that never goes negative.
    pub fn new(mut defs: Vec<KindDef>, default: AccountKind) -> Result<Kinds, MoneyError> {
        defs.sort_by_key(|d| d.id);
        if defs.is_empty() || defs.len() > MAX_KINDS || defs.windows(2).any(|w| w[0].id == w[1].id)
        {
            return Err(MoneyError::Kinds);
        }
        if defs.iter().filter(|d| d.cash).count() > 1 {
            return Err(MoneyError::Cash);
        }
        if defs.iter().any(|d| d.floor > 0 || d.floor < -WALLET_MAX) {
            return Err(MoneyError::Floor);
        }
        match defs.iter().find(|d| d.id == default) {
            Some(d) if d.floor == 0 => Ok(Kinds { defs, default }),
            _ => Err(MoneyError::Default),
        }
    }

    /// The implicit configuration without `[economy.accounts]`: the
    /// default kind alone, transferable, as the single wallet always was.
    pub fn implicit(default: AccountKind) -> Kinds {
        let label = Label::parse(default.as_str()).unwrap_or_else(|_| unreachable_label());
        Kinds {
            defs: vec![KindDef {
                id: default,
                label,
                transferable: true,
                cash: false,
                floor: 0,
            }],
            default,
        }
    }

    pub fn default_kind(&self) -> AccountKind {
        self.default
    }

    pub fn get(&self, id: &AccountKind) -> Option<&KindDef> {
        self.defs.iter().find(|d| d.id == *id)
    }

    /// Every kind, ordered by ID.
    pub fn iter(&self) -> impl Iterator<Item = &KindDef> {
        self.defs.iter()
    }
}

/// A kind ID is always a valid label (1 to 32 ASCII characters).
fn unreachable_label() -> Label {
    Label::parse("account").expect("a fixed label")
}

/// The reason a resource gives for pay, a charge or an invoice: 1 to 48
/// characters of `a-z 0-9 . _ -`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MoneyReason(String);

impl MoneyReason {
    pub fn parse(text: &str) -> Result<MoneyReason, MoneyError> {
        let b = text.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= MAX_REASON
            && b.iter().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            });
        if ok {
            Ok(MoneyReason(text.to_owned()))
        } else {
            Err(MoneyError::Reason)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Debit `amount` from `balance`, never below `floor`.
pub fn debit(balance: i64, amount: Amount, floor: i64) -> Result<i64, ReceiptReason> {
    i64::try_from(amount.get())
        .ok()
        .and_then(|a| balance.checked_sub(a))
        .filter(|after| *after >= floor)
        .ok_or(ReceiptReason::InsufficientFunds)
}

/// Credit `amount` to `balance`, never above `max`.
pub fn credit(balance: i64, amount: Amount, max: i64) -> Result<i64, ReceiptReason> {
    i64::try_from(amount.get())
        .ok()
        .and_then(|a| balance.checked_add(a))
        .filter(|after| *after <= max)
        .ok_or(ReceiptReason::LimitExceeded)
}

/// One side of a planned posting: before and after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub before: i64,
    pub after: i64,
}

/// Debit one wallet and credit another by `amount`: funds first, then the
/// destination's limit.
pub fn plan_pair(
    from: i64,
    floor: i64,
    to: i64,
    max: i64,
    amount: Amount,
) -> Result<(Step, Step), ReceiptReason> {
    let from_after = debit(from, amount, floor)?;
    let to_after = credit(to, amount, max)?;
    Ok((
        Step {
            before: from,
            after: from_after,
        },
        Step {
            before: to,
            after: to_after,
        },
    ))
}

/// JSON text of an optional token in a canonical intent: the token in
/// quotes or `null`. Tokens and keys need no escaping.
pub(crate) fn opt(v: Option<&str>) -> String {
    v.map_or_else(|| "null".to_owned(), |s| format!("\"{s}\""))
}

/// `money.move`: between two kinds of the actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveMoney {
    pub from: AccountKind,
    pub to: AccountKind,
    pub amount: Amount,
}

impl MoveMoney {
    pub fn new(
        from: AccountKind,
        to: AccountKind,
        amount: Amount,
    ) -> Result<MoveMoney, MoneyError> {
        if from == to {
            return Err(MoneyError::SameKind);
        }
        Ok(MoveMoney { from, to, amount })
    }

    pub fn intent(&self) -> String {
        format!(
            "[\"money.move\",\"{MOVE_VERSION}\",\"{}\",\"{}\",\"{}\"]",
            self.from, self.to, self.amount
        )
    }
}

/// `money.pay`: issuance into a character's kind under the caller's budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayMoney {
    /// `None`: the actor.
    pub target: Option<CharacterId>,
    pub kind: AccountKind,
    pub amount: Amount,
    pub reason: MoneyReason,
}

impl PayMoney {
    /// The character paid: the named one or the actor.
    pub fn target<'a>(&'a self, actor: &'a CharacterId) -> &'a CharacterId {
        self.target.as_ref().unwrap_or(actor)
    }

    /// The canonical tuple, with the target resolved: naming oneself equals
    /// omitting the target.
    pub fn intent(&self, actor: &CharacterId) -> String {
        format!(
            "[\"money.pay\",\"{PAY_VERSION}\",\"{}\",\"{}\",\"{}\",\"{}\"]",
            self.target(actor).as_str(),
            self.kind,
            self.amount,
            self.reason.as_str()
        )
    }
}

/// `money.charge`: a debit credited to a group account or to the sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChargeMoney {
    pub target: Option<CharacterId>,
    pub kind: AccountKind,
    pub amount: Amount,
    pub reason: MoneyReason,
    pub to_group: Option<GroupId>,
}

impl ChargeMoney {
    pub fn target<'a>(&'a self, actor: &'a CharacterId) -> &'a CharacterId {
        self.target.as_ref().unwrap_or(actor)
    }

    pub fn intent(&self, actor: &CharacterId) -> String {
        format!(
            "[\"money.charge\",\"{CHARGE_VERSION}\",\"{}\",\"{}\",\"{}\",\"{}\",{}]",
            self.target(actor).as_str(),
            self.kind,
            self.amount,
            self.reason.as_str(),
            opt(self.to_group.as_ref().map(GroupId::as_str))
        )
    }
}

/// Which way `money.groupMove` goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// From the actor's default kind into the group account.
    Deposit,
    /// From the group account into the actor's default kind.
    Withdraw,
}

impl Direction {
    pub fn parse(text: &str) -> Result<Direction, MoneyError> {
        match text {
            "deposit" => Ok(Direction::Deposit),
            "withdraw" => Ok(Direction::Withdraw),
            _ => Err(MoneyError::Direction),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Direction::Deposit => "deposit",
            Direction::Withdraw => "withdraw",
        }
    }
}

/// `money.groupMove`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMove {
    pub group: GroupId,
    pub direction: Direction,
    pub amount: Amount,
}

impl GroupMove {
    pub fn intent(&self) -> String {
        format!(
            "[\"money.groupMove\",\"{GROUP_MOVE_VERSION}\",\"{}\",\"{}\",\"{}\"]",
            self.group.as_str(),
            self.direction.as_str(),
            self.amount
        )
    }

    /// The ledger reason of the move.
    pub fn ledger_reason(&self) -> &'static str {
        match self.direction {
            Direction::Deposit => "group.deposit",
            Direction::Withdraw => "group.withdraw",
        }
    }
}

/// A group account (`[groups.<id>] account = true`): who may view it,
/// withdraw from it and invoice for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupAccount {
    pub min_grade: Grade,
}

impl GroupAccount {
    /// View, withdraw and invoice: a member at the minimum grade or above.
    pub fn manages(&self, grade: Option<Grade>) -> bool {
        grade.is_some_and(|g| g >= self.min_grade)
    }

    /// Deposit: any member.
    pub fn deposits(&self, grade: Option<Grade>) -> bool {
        grade.is_some()
    }
}

/// An invoice ID: `inv` and the sequence of its creation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InvoiceId(String);

impl InvoiceId {
    pub fn from_sequence(sequence: u64) -> InvoiceId {
        InvoiceId(format!("inv{sequence}"))
    }

    pub fn parse(text: &str) -> Result<InvoiceId, MoneyError> {
        let digits = text.strip_prefix("inv").ok_or(MoneyError::Invoice)?;
        let n = fsx_types::num::parse_decimal("invoice", digits, i64::MAX as u64)
            .map_err(|_| MoneyError::Invoice)?;
        if n == 0 {
            return Err(MoneyError::Invoice);
        }
        Ok(InvoiceId(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `invoice.create`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateInvoice {
    pub to: CharacterId,
    pub amount: Amount,
    pub reason: MoneyReason,
    pub from_group: Option<GroupId>,
}

impl CreateInvoice {
    pub fn intent(&self) -> String {
        format!(
            "[\"invoice.create\",\"{INVOICE_VERSION}\",\"{}\",\"{}\",\"{}\",{}]",
            self.to.as_str(),
            self.amount,
            self.reason.as_str(),
            opt(self.from_group.as_ref().map(GroupId::as_str))
        )
    }
}

/// Who an invoice is from, as `invoice.list` and its events show it:
/// `fromLabel`, 1 to 64 printable characters other than `"` and `\\`, trimmed
/// of no space (the issuer chooses its text).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InvoiceLabel(String);

impl InvoiceLabel {
    pub fn parse(text: &str) -> Result<InvoiceLabel, MoneyError> {
        let n = text.chars().count();
        let ok = (1..=MAX_INVOICE_LABEL).contains(&n)
            && text.trim() == text
            && text
                .chars()
                .all(|c| !c.is_control() && c != '"' && c != '\\');
        if ok {
            Ok(InvoiceLabel(text.to_owned()))
        } else {
            Err(MoneyError::Label)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `invoice.createAny`: an invoice a resource issues itself (rent, a scripted
/// fine), paid like any invoice into a group account or the sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateResourceInvoice {
    pub to: CharacterId,
    pub amount: Amount,
    pub reason: MoneyReason,
    pub from_label: InvoiceLabel,
    /// The group account it pays; `None` pays the sink.
    pub to_group: Option<GroupId>,
}

impl CreateResourceInvoice {
    pub fn intent(&self) -> String {
        format!(
            "[\"invoice.createAny\",\"{RESOURCE_INVOICE_VERSION}\",\"{}\",\"{}\",\"{}\",\"{}\",{}]",
            self.to.as_str(),
            self.amount,
            self.reason.as_str(),
            self.from_label.as_str(),
            opt(self.to_group.as_ref().map(GroupId::as_str))
        )
    }
}

/// `invoice.cancelAny` of a resource's own invoice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CancelResourceInvoice {
    pub invoice: InvoiceId,
}

impl CancelResourceInvoice {
    pub fn intent(&self) -> String {
        format!(
            "[\"invoice.cancelAny\",\"{RESOURCE_INVOICE_VERSION}\",\"{}\"]",
            self.invoice.as_str()
        )
    }
}

/// `invoice.pay` and `invoice.cancel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvoiceAction {
    Pay,
    Cancel,
}

impl InvoiceAction {
    pub const fn command(self) -> &'static str {
        match self {
            InvoiceAction::Pay => "invoice.pay",
            InvoiceAction::Cancel => "invoice.cancel",
        }
    }

    /// The status an invoice takes when the action commits.
    pub const fn status(self) -> InvoiceStatus {
        match self {
            InvoiceAction::Pay => InvoiceStatus::Paid,
            InvoiceAction::Cancel => InvoiceStatus::Cancelled,
        }
    }
}

/// An action on one invoice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseInvoice {
    pub action: InvoiceAction,
    pub invoice: InvoiceId,
}

impl CloseInvoice {
    pub fn intent(&self) -> String {
        format!(
            "[\"{}\",\"{INVOICE_VERSION}\",\"{}\"]",
            self.action.command(),
            self.invoice.as_str()
        )
    }
}

/// Where an invoice stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvoiceStatus {
    Open,
    Paid,
    Cancelled,
}

impl InvoiceStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            InvoiceStatus::Open => "open",
            InvoiceStatus::Paid => "paid",
            InvoiceStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<InvoiceStatus> {
        [
            InvoiceStatus::Open,
            InvoiceStatus::Paid,
            InvoiceStatus::Cancelled,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }
}

/// Who sent an invoice: a character (`invoice.create`) or a resource
/// (`invoice.createAny`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvoiceFrom {
    Character(CharacterId),
    Resource(ResourceName),
}

/// An invoice as the executor reads it inside the transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvoiceFacts {
    pub from: InvoiceFrom,
    pub recipient: CharacterId,
    pub status: InvoiceStatus,
}

/// Decide `invoice.cancelAny` by `resource`: `None` unless it issued the
/// invoice (any other looks missing). A closed invoice is `STATE_CHANGED`.
pub fn plan_cancel_any(
    facts: Option<&InvoiceFacts>,
    resource: &ResourceName,
) -> Option<Result<(), ReceiptReason>> {
    let f = facts?;
    if f.from != InvoiceFrom::Resource(resource.clone()) {
        return None;
    }
    Some(if f.status == InvoiceStatus::Open {
        Ok(())
    } else {
        Err(ReceiptReason::StateChanged)
    })
}

/// Decide an action on an invoice by `actor`. `None`: the invoice is
/// unknown to this actor (another's invoices look exactly like missing
/// ones). A closed invoice is `STATE_CHANGED`.
pub fn plan_close(
    facts: Option<&InvoiceFacts>,
    action: InvoiceAction,
    actor: &CharacterId,
) -> Option<Result<(), ReceiptReason>> {
    let f = facts?;
    let party = match (action, &f.from) {
        (InvoiceAction::Pay, _) => Some(&f.recipient),
        (InvoiceAction::Cancel, InvoiceFrom::Character(sender)) => Some(sender),
        // A resource's invoice is cancelled only by that resource.
        (InvoiceAction::Cancel, InvoiceFrom::Resource(_)) => None,
    };
    if party != Some(actor) {
        return None;
    }
    Some(if f.status == InvoiceStatus::Open {
        Ok(())
    } else {
        Err(ReceiptReason::StateChanged)
    })
}

/// A resource's money budget (`[resources.<name>.budgets]`). A part that is
/// not set has no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Budget {
    pub per_hour: Option<Amount>,
    pub per_call: Option<Amount>,
}

impl Budget {
    /// `amount` on top of `spent` within the last hour.
    pub fn allows(&self, spent: u64, amount: Amount) -> Result<(), ReceiptReason> {
        let within_hour = self.per_hour.is_none_or(|most| {
            spent
                .checked_add(amount.get())
                .is_some_and(|t| t <= most.get())
        });
        let within_call = self.per_call.is_none_or(|most| amount <= most);
        if !within_call || !within_hour {
            return Err(ReceiptReason::BudgetExceeded);
        }
        Ok(())
    }
}

/// Where payroll draws from (`[economy.payroll] source`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayrollSource {
    Issuance,
    Group,
}

impl PayrollSource {
    pub fn parse(text: &str) -> Option<PayrollSource> {
        match text {
            "issuance" => Some(PayrollSource::Issuance),
            "group" => Some(PayrollSource::Group),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            PayrollSource::Issuance => "issuance",
            PayrollSource::Group => "group",
        }
    }
}

/// `[economy.payroll]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayrollSettings {
    pub interval_minutes: u32,
    /// Percent of the salary paid off duty, 0 to 100.
    pub off_duty_ratio: u8,
    pub source: PayrollSource,
}

impl PayrollSettings {
    pub fn interval_ms(&self) -> i64 {
        i64::from(self.interval_minutes) * 60_000
    }

    /// The start of the interval holding `now_ms`, in Unix milliseconds.
    pub fn interval_start(&self, now_ms: i64) -> i64 {
        let every = self.interval_ms().max(1);
        now_ms.div_euclid(every) * every
    }
}

/// What one selected character is owed for an interval: the salary on
/// duty, the ratio of it (rounded down) off duty.
pub fn salary_due(salary: u64, on_duty: bool, off_duty_ratio: u8) -> u64 {
    if on_duty {
        return salary;
    }
    let ratio = u128::from(off_duty_ratio.min(100));
    // At most 9e12 * 100: no overflow in u128, and the result fits u64.
    u64::try_from(u128::from(salary) * ratio / 100).unwrap_or(0)
}

/// What a grade earns for an interval: its `off_duty_pay` off duty when the
/// grade sets one, otherwise [`salary_due`].
pub fn pay_due(salary: u64, off_duty_pay: Option<u64>, on_duty: bool, off_duty_ratio: u8) -> u64 {
    match off_duty_pay {
        Some(pay) if !on_duty => pay,
        _ => salary_due(salary, on_duty, off_duty_ratio),
    }
}

/// Why a payroll payment was skipped (audited, never a refusal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayrollSkip {
    /// The group account holds less than the salary.
    GroupShort,
    /// The group has no account (`source = "group"`).
    NoAccount,
    /// Issuance would pass `economy.clearing_floor`.
    IssuanceFloor,
    /// The character's default kind would pass the balance limit.
    LimitExceeded,
}

impl PayrollSkip {
    pub const fn as_str(self) -> &'static str {
        match self {
            PayrollSkip::GroupShort => "group_short",
            PayrollSkip::NoAccount => "no_account",
            PayrollSkip::IssuanceFloor => "issuance_floor",
            PayrollSkip::LimitExceeded => "limit_exceeded",
        }
    }
}

/// The other side of a ledger entry as `money.history` shows it. Never the
/// counterparty's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counterparty {
    /// Another character.
    Character,
    /// Another kind of the same character (`money.move`).
    Own,
    Group,
    Merchant,
    /// Issuance: openings, pay and payroll from issuance.
    Issuance,
    /// Charges to the sink.
    Sink,
    /// A joint account.
    Account,
}

impl Counterparty {
    pub const fn as_str(self) -> &'static str {
        match self {
            Counterparty::Character => "character",
            Counterparty::Own => "self",
            Counterparty::Group => "group",
            Counterparty::Merchant => "merchant",
            Counterparty::Issuance => "issuance",
            Counterparty::Sink => "sink",
            Counterparty::Account => "account",
        }
    }
}
