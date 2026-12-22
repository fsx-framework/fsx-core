// SPDX-License-Identifier: GPL-3.0-only
//! Joint bank accounts and the payroll pause (module `economy`).
//!
//! A character creates a joint account and becomes its one owner. Members
//! hold one role each, ranked from `owner` down through `manage`,
//! `withdraw` and `deposit` to `view`: every role may view the balance and
//! history, `deposit` and up
//! may pay in from their own default kind, `withdraw` and up may take out
//! and transfer, `manage` and up may add, remove and re-role members below
//! `manage`, and only the owner may grant or take `manage`. The owner never
//! leaves and never changes role. Every input here forms the canonical
//! tuple compared for receipt equality and decides against the stored
//! account with the first applicable business refusal in a fixed order.

use crate::money::{Direction, MoneyReason};
use fsx_types::{Amount, CharacterId, ReceiptReason};
use std::fmt;

/// Command schema versions recorded in receipts.
pub const CREATE_VERSION: &str = "1.0";
pub const MEMBER_VERSION: &str = "1.0";
pub const MOVE_VERSION: &str = "1.0";
pub const TRANSFER_VERSION: &str = "1.0";
pub const PAYROLL_PAUSE_VERSION: &str = "1.0";
/// The longest account label, in characters and bytes.
pub const MAX_LABEL_CHARS: usize = 48;
pub const MAX_LABEL_BYTES: usize = 192;
/// Bounds and defaults of `[economy.joint_accounts]`.
pub const MAX_PER_CHARACTER: u32 = 16;
pub const DEFAULT_PER_CHARACTER: u32 = 2;
pub const MAX_MEMBERS: u32 = 32;
pub const DEFAULT_MEMBERS: u32 = 8;
/// The ledger reasons of joint account moves.
pub const DEPOSIT_REASON: &str = "account.deposit";
pub const WITHDRAW_REASON: &str = "account.withdraw";

/// Why a joint account input was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Account,
    Label,
    Role,
    Owner,
    Target,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InputError::Account => "accountId is acc followed by a positive decimal number",
            InputError::Label => "label is 1-48 characters without control characters",
            InputError::Role => "role is owner, manage, withdraw, deposit or view",
            InputError::Owner => "the owner role is the creator's and cannot be given",
            InputError::Target => "give exactly one of toCharacterId, toAccountId and toNumber",
        })
    }
}

impl std::error::Error for InputError {}

/// A joint account's opaque ID: `acc` and the sequence of its creation.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JointAccountId(String);

impl JointAccountId {
    pub fn from_sequence(sequence: u64) -> JointAccountId {
        JointAccountId(format!("acc{sequence}"))
    }

    pub fn parse(text: &str) -> Result<JointAccountId, InputError> {
        let digits = text.strip_prefix("acc").ok_or(InputError::Account)?;
        let ok = !digits.is_empty()
            && digits.len() <= 19
            && !digits.starts_with('0')
            && digits.bytes().all(|b| b.is_ascii_digit());
        if ok {
            Ok(JointAccountId(text.to_owned()))
        } else {
            Err(InputError::Account)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for JointAccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JointAccountId({})", self.0)
    }
}

impl fmt::Display for JointAccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A joint account's label: 1–48 characters, at most 192 bytes, no
/// control characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointLabel(String);

impl JointLabel {
    pub fn parse(text: &str) -> Result<JointLabel, InputError> {
        let chars = text.chars().count();
        let ok = (1..=MAX_LABEL_CHARS).contains(&chars)
            && text.len() <= MAX_LABEL_BYTES
            && !text.chars().any(char::is_control)
            && text.trim() == text;
        if ok {
            Ok(JointLabel(text.to_owned()))
        } else {
            Err(InputError::Label)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A member's role, ranked from `view` up to `owner`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JointRole {
    View,
    Deposit,
    Withdraw,
    Manage,
    Owner,
}

impl JointRole {
    pub fn parse(text: &str) -> Result<JointRole, InputError> {
        Ok(match text {
            "owner" => JointRole::Owner,
            "manage" => JointRole::Manage,
            "withdraw" => JointRole::Withdraw,
            "deposit" => JointRole::Deposit,
            "view" => JointRole::View,
            _ => return Err(InputError::Role),
        })
    }

    /// A role that may be given: any but `owner`.
    pub fn parse_given(text: &str) -> Result<JointRole, InputError> {
        match JointRole::parse(text)? {
            JointRole::Owner => Err(InputError::Owner),
            role => Ok(role),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            JointRole::Owner => "owner",
            JointRole::Manage => "manage",
            JointRole::Withdraw => "withdraw",
            JointRole::Deposit => "deposit",
            JointRole::View => "view",
        }
    }

    pub fn deposits(self) -> bool {
        self >= JointRole::Deposit
    }

    pub fn withdraws(self) -> bool {
        self >= JointRole::Withdraw
    }

    /// Whether this role may give, change or take away `role` (the
    /// member's role before or after): the owner any role but `owner`, a
    /// manager only those below `manage`.
    pub fn governs(self, role: JointRole) -> bool {
        match self {
            JointRole::Owner => role != JointRole::Owner,
            JointRole::Manage => role < JointRole::Manage,
            _ => false,
        }
    }
}

/// `[economy.joint_accounts]`: memberships per character (owned ones
/// included) and members per account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JointSettings {
    pub max_per_character: u32,
    pub max_members: u32,
}

impl Default for JointSettings {
    fn default() -> JointSettings {
        JointSettings {
            max_per_character: DEFAULT_PER_CHARACTER,
            max_members: DEFAULT_MEMBERS,
        }
    }
}

/// `accounts.create`: a joint account owned by the actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateJoint {
    pub label: JointLabel,
}

impl CreateJoint {
    pub fn intent(&self) -> String {
        format!(
            "[\"accounts.create\",\"{CREATE_VERSION}\",{}]",
            serde_json::Value::from(self.label.as_str())
        )
    }

    /// `LIMIT_EXCEEDED` when the actor already holds `held` memberships.
    pub fn plan(&self, held: u32, settings: JointSettings) -> Result<(), ReceiptReason> {
        if held >= settings.max_per_character {
            return Err(ReceiptReason::LimitExceeded);
        }
        Ok(())
    }
}

/// What a membership change does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberAction {
    /// `accounts.addMember` with this role.
    Add(JointRole),
    /// `accounts.setRole` to this role.
    SetRole(JointRole),
    /// `accounts.removeMember`.
    Remove,
}

/// `accounts.addMember`, `accounts.setRole` and `accounts.removeMember`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeMember {
    pub account: JointAccountId,
    pub character: CharacterId,
    pub action: MemberAction,
}

/// What a membership plan reads: the actor's and the member's roles, the
/// member's other memberships and the account's member count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberFacts {
    pub actor: JointRole,
    pub member: Option<JointRole>,
    /// The member is an active character in the economy.
    pub member_active: bool,
    pub member_holds: u32,
    pub members: u32,
}

impl ChangeMember {
    pub fn command(&self) -> &'static str {
        match self.action {
            MemberAction::Add(_) => "accounts.addMember",
            MemberAction::SetRole(_) => "accounts.setRole",
            MemberAction::Remove => "accounts.removeMember",
        }
    }

    pub fn intent(&self) -> String {
        let role = match self.action {
            MemberAction::Add(r) | MemberAction::SetRole(r) => format!(",\"{}\"", r.as_str()),
            MemberAction::Remove => String::new(),
        };
        format!(
            "[\"{}\",\"{MEMBER_VERSION}\",\"{}\",\"{}\"{role}]",
            self.command(),
            self.account,
            self.character.as_str()
        )
    }

    /// The member's role afterwards (`None`: removed), or the refusal:
    /// `POLICY_DENIED` when the actor may not govern the member's role
    /// before or after (a member may always leave on its own), then
    /// `RECIPIENT_UNAVAILABLE` for a new member who is not an active
    /// character, `STATE_CHANGED` when the member is already in (add) or
    /// not in (change, remove), and `LIMIT_EXCEEDED` past either limit.
    pub fn plan(
        &self,
        actor: &CharacterId,
        facts: MemberFacts,
        settings: JointSettings,
    ) -> Result<Option<JointRole>, ReceiptReason> {
        let leaving = self.action == MemberAction::Remove
            && *actor == self.character
            && facts.actor != JointRole::Owner;
        let allowed = leaving
            || match self.action {
                MemberAction::Add(r) => facts.actor.governs(r),
                MemberAction::SetRole(r) => {
                    facts.actor.governs(r) && facts.member.is_none_or(|m| facts.actor.governs(m))
                }
                MemberAction::Remove => facts.member.is_none_or(|m| facts.actor.governs(m)),
            };
        if !allowed {
            return Err(ReceiptReason::PolicyDenied);
        }
        match self.action {
            MemberAction::Add(role) => {
                if !facts.member_active {
                    return Err(ReceiptReason::RecipientUnavailable);
                }
                if facts.member.is_some() {
                    return Err(ReceiptReason::StateChanged);
                }
                if facts.members >= settings.max_members
                    || facts.member_holds >= settings.max_per_character
                {
                    return Err(ReceiptReason::LimitExceeded);
                }
                Ok(Some(role))
            }
            MemberAction::SetRole(role) => match facts.member {
                Some(_) => Ok(Some(role)),
                None => Err(ReceiptReason::StateChanged),
            },
            MemberAction::Remove => match facts.member {
                Some(_) => Ok(None),
                None => Err(ReceiptReason::StateChanged),
            },
        }
    }
}

/// `accounts.deposit` and `accounts.withdraw`: between the actor's default
/// kind and the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointMove {
    pub account: JointAccountId,
    pub direction: Direction,
    pub amount: Amount,
}

impl JointMove {
    pub fn command(&self) -> &'static str {
        match self.direction {
            Direction::Deposit => "accounts.deposit",
            Direction::Withdraw => "accounts.withdraw",
        }
    }

    pub fn intent(&self) -> String {
        format!(
            "[\"{}\",\"{MOVE_VERSION}\",\"{}\",\"{}\"]",
            self.command(),
            self.account,
            self.amount
        )
    }

    pub fn ledger_reason(&self) -> &'static str {
        match self.direction {
            Direction::Deposit => DEPOSIT_REASON,
            Direction::Withdraw => WITHDRAW_REASON,
        }
    }

    /// The role it needs: `POLICY_DENIED` below it.
    pub fn allowed(&self, role: JointRole) -> Result<(), ReceiptReason> {
        let ok = match self.direction {
            Direction::Deposit => role.deposits(),
            Direction::Withdraw => role.withdraws(),
        };
        ok.then_some(()).ok_or(ReceiptReason::PolicyDenied)
    }
}

/// Where `accounts.transfer` sends money.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JointTarget {
    /// A character's default kind.
    Character(CharacterId),
    /// Another joint account.
    Account(JointAccountId),
    /// A public number of kind `account`: a character's or a joint
    /// account's.
    Number(String),
}

/// `accounts.transfer`: from the account to a character or another
/// account, by a member with `withdraw` or above.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointTransfer {
    pub account: JointAccountId,
    pub to: JointTarget,
    pub amount: Amount,
    pub reason: MoneyReason,
}

impl JointTransfer {
    pub fn intent(&self) -> String {
        let (kind, id) = match &self.to {
            JointTarget::Character(c) => ("character", c.as_str().to_owned()),
            JointTarget::Account(a) => ("account", a.as_str().to_owned()),
            JointTarget::Number(n) => ("number", n.clone()),
        };
        format!(
            "[\"accounts.transfer\",\"{TRANSFER_VERSION}\",\"{}\",\"{kind}\",{},\"{}\",\"{}\"]",
            self.account,
            serde_json::Value::from(id),
            self.amount,
            self.reason.as_str()
        )
    }
}

/// `money.setPayroll`: pause or resume a character's paychecks, by staff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetPayroll {
    pub character: CharacterId,
    pub paused: bool,
    pub reason: MoneyReason,
}

impl SetPayroll {
    pub fn intent(&self) -> String {
        format!(
            "[\"money.setPayroll\",\"{PAYROLL_PAUSE_VERSION}\",\"{}\",{},\"{}\"]",
            self.character.as_str(),
            self.paused,
            self.reason.as_str()
        )
    }
}
