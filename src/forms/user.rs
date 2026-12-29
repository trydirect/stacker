use crate::models::user::User as UserModel;
use serde_derive::{Deserialize, Serialize};
use serde_json::Value;
use serde_valid::Validate;

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserForm {
    pub user: User,
}

//todo deref for UserForm. userForm.id, userForm.first_name

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct User {
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "first_name")]
    pub first_name: Option<String>,
    #[serde(rename = "last_name")]
    pub last_name: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub email: String,
    #[serde(rename = "email_confirmed")]
    pub email_confirmed: bool,
    #[serde(default, alias = "mfaVerified", alias = "mfa_verified")]
    pub mfa_verified: Option<bool>,
    #[serde(default, alias = "twoFactorVerified", alias = "two_factor_verified")]
    pub two_factor_verified: Option<bool>,
    pub social: Option<bool>,
    pub website: Option<String>,
    pub currency: Value,
    pub phone: Option<String>,
    #[serde(rename = "password_change_required")]
    pub password_change_required: Value,
    pub photo: Option<String>,
    pub country: Option<String>,
    #[serde(rename = "billing_first_name")]
    pub billing_first_name: Value,
    #[serde(rename = "billing_last_name")]
    pub billing_last_name: Value,
    #[serde(rename = "billing_postcode")]
    pub billing_postcode: Option<String>,
    #[serde(rename = "billing_address_1")]
    pub billing_address_1: Option<String>,
    #[serde(rename = "billing_address_2")]
    pub billing_address_2: Option<String>,
    #[serde(rename = "billing_city")]
    pub billing_city: Option<String>,
    #[serde(rename = "billing_country_code")]
    pub billing_country_code: Option<String>,
    #[serde(rename = "billing_country_area")]
    pub billing_country_area: Option<String>,
    pub tokens: Option<Vec<Token>>,
    pub subscriptions: Option<Vec<Subscription>>,
    pub plan: Option<Plan>,
    #[serde(rename = "deployments_left")]
    pub deployments_left: Value,
    #[serde(rename = "suspension_hints")]
    pub suspension_hints: Option<SuspensionHints>,
    pub role: String,
    /// Every role of the user; `role` carries one of them in no fixed order.
    #[serde(default)]
    pub roles: Vec<String>,
}

impl User {
    /// `deployments_left` typed: the User Service's ready deploy counter
    /// (plan-numeric-limits contract, tests/contracts/plan-numeric-limits.contract.json).
    /// A number or numeric string; null/absent is "no deployment counter".
    pub fn deployments_left_count(&self) -> Option<i64> {
        crate::connectors::user_service::plan::deployments_left_count(Some(&self.deployments_left))
    }
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    pub provider: String,
    pub expired: bool,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    #[serde(rename = "subscription_id")]
    pub subscription_id: i64,
    #[serde(rename = "user_id")]
    pub user_id: i64,
    #[serde(rename = "date_created")]
    pub date_created: Option<String>,
    #[serde(rename = "date_updated")]
    pub date_updated: Option<String>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    #[serde(rename = "supported_stacks")]
    pub supported_stacks: SupportedStacks,
    #[serde(rename = "date_end")]
    pub date_end: Value,
    pub name: String,
    pub code: String,
    pub includes: Vec<Include>,
    pub team: String,
    #[serde(rename = "billing_email")]
    pub billing_email: String,
    #[serde(rename = "date_of_purchase")]
    pub date_of_purchase: String,
    pub currency: Option<String>,
    pub price: Option<String>,
    pub period: Option<String>,
    #[serde(rename = "date_start")]
    pub date_start: String,
    pub active: bool,
    #[serde(rename = "billing_id")]
    pub billing_id: Option<String>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportedStacks {
    pub monthly: Option<i64>,
    pub annually: Option<i64>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Include {
    pub name: String,
    pub code: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuspensionHints {
    pub days: i64,
    pub reason: String,
}

/// The role Casbin checks. `/me` carries one role in `role` in no fixed order
/// (User Service `me_roles`), and only some role names map onto Casbin groups:
/// a user who also holds `suspended` (account deletion) or another unmapped
/// role could come out as that role and be refused every route. So the access
/// role is the first role Casbin knows, in a fixed order — `root` is the User
/// Service role that grants admin access, so a user who has it is an admin
/// whichever role `role` carries.
const ACCESS_ROLES: [&str; 4] = ["root", "vendor", "creator", "user"];

/// The `/me` role of an account that is suspended (pending deletion). It is
/// never the access role; it makes the account read-only (`User::suspended`).
pub const SUSPENDED_ROLE: &str = "suspended";

fn access_role(role: String, roles: &[String]) -> String {
    for candidate in ACCESS_ROLES {
        if roles.iter().any(|r| r == candidate) {
            return candidate.to_string();
        }
    }
    role
}

impl TryInto<UserModel> for UserForm {
    type Error = String;
    fn try_into(self) -> Result<UserModel, Self::Error> {
        let suspended = self.user.roles.iter().any(|r| r == SUSPENDED_ROLE);
        Ok(UserModel {
            id: self.user.id,
            first_name: self.user.first_name.unwrap_or("Noname".to_string()),
            last_name: self.user.last_name.unwrap_or("Noname".to_string()),
            email: self.user.email,
            email_confirmed: self.user.email_confirmed,
            role: access_role(self.user.role, &self.user.roles),
            suspended,
            mfa_verified: self.user.mfa_verified.unwrap_or(false)
                || self.user.two_factor_verified.unwrap_or(false),
            access_token: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me(roles: serde_json::Value) -> UserModel {
        let mut user = serde_json::json!({
            "_id": "u1", "email": "u@example.com", "email_confirmed": true,
            "deployments_left": 1, "role": "creator", "currency": null,
            "password_change_required": false, "billing_first_name": null, "billing_last_name": null
        });
        if !roles.is_null() {
            user["roles"] = roles;
        }
        let form: UserForm = serde_json::from_value(serde_json::json!({ "user": user })).unwrap();
        form.try_into().unwrap()
    }

    #[test]
    fn root_among_the_roles_is_the_access_role() {
        // `role` holds one role in no fixed order: creator here, root as well.
        assert_eq!(me(serde_json::json!(["creator", "root"])).role, "root");
    }

    #[test]
    fn without_root_the_single_role_stays() {
        assert_eq!(me(serde_json::json!(["creator", "user"])).role, "creator");
        assert_eq!(
            me(serde_json::Value::Null).role,
            "creator",
            "an older /me without `roles`"
        );
    }

    #[test]
    fn a_role_casbin_does_not_know_never_wins_the_access_role() {
        // Regression: a user holding `suspended` (account deletion) alongside
        // `user` was refused every route — including DELETE /cloud/:id —
        // whenever the User Service listed the unmapped role first. The access
        // role must come from the roles Casbin maps, whichever order /me lists.
        // `listed` mirrors the User Service: `role` is the first of `roles`.
        fn listed(roles: &[&str]) -> UserModel {
            let mut user = serde_json::json!({
                "_id": "u1", "email": "u@example.com", "email_confirmed": true,
                "deployments_left": 1, "role": roles[0], "currency": null,
                "password_change_required": false,
                "billing_first_name": null, "billing_last_name": null
            });
            user["roles"] = serde_json::json!(roles);
            let form: UserForm =
                serde_json::from_value(serde_json::json!({ "user": user })).unwrap();
            form.try_into().unwrap()
        }

        assert_eq!(listed(&["suspended", "user"]).role, "user");
        assert_eq!(listed(&["user", "suspended"]).role, "user");
        assert_eq!(listed(&["delete_requested", "creator"]).role, "creator");
        assert_eq!(listed(&["guest", "vendor"]).role, "vendor");
    }

    #[test]
    fn suspended_role_marks_the_account_suspended_not_the_access_role() {
        // Pentest 2026-12-28 #16: a suspended account kept full write access.
        let suspended = me(serde_json::json!(["user", "suspended"]));
        assert!(suspended.suspended);
        assert_eq!(suspended.role, "user", "reads keep the user's access role");

        assert!(!me(serde_json::json!(["creator", "user"])).suspended);
        assert!(
            !me(serde_json::Value::Null).suspended,
            "an older /me without `roles`"
        );
    }
}
