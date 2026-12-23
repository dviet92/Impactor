use std::collections::HashMap;

use plist::{Dictionary, Value};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::Error;

use super::{DeveloperSession, QHResponseMeta};
use crate::developer::strip_invalid_chars;
use crate::developer_endpoint;

/// The groups of each team as this session knows them, by team ID.
pub(crate) type KnownAppGroups = Mutex<HashMap<String, Vec<ApplicationGroup>>>;

/// Finds the group `identifier`, or creates it.
///
/// An app and its extensions are registered at the same time and usually share
/// a group. Left to themselves each finds it missing and creates it, and Apple
/// refuses all but the first, which failed the whole install. So `known` stays
/// locked from looking to creating.
async fn ensure_app_group(
    known: &KnownAppGroups,
    team_id: &str,
    identifier: &str,
    list: impl AsyncFn() -> Result<Vec<ApplicationGroup>, Error>,
    create: impl AsyncFn() -> Result<ApplicationGroup, Error>,
) -> Result<ApplicationGroup, Error> {
    let find = |groups: &[ApplicationGroup]| {
        groups
            .iter()
            .find(|group| group.identifier == identifier)
            .cloned()
    };

    let mut known = known.lock().await;
    if !known.contains_key(team_id) {
        known.insert(team_id.to_string(), list().await?);
    }
    let groups = known.entry(team_id.to_string()).or_default();
    if let Some(group) = find(groups) {
        return Ok(group);
    }

    match create().await {
        Ok(group) => {
            groups.push(group.clone());
            Ok(group)
        }
        // Another device's install under the same account may have been first.
        Err(error @ Error::DeveloperApi { .. }) => {
            *groups = list().await?;
            find(groups).ok_or(error)
        }
        Err(error) => Err(error),
    }
}

impl DeveloperSession {
    pub async fn qh_list_app_groups(&self, team_id: &String) -> Result<AppGroupsResponse, Error> {
        let endpoint = developer_endpoint!("/QH65B2/ios/listApplicationGroups.action");

        let mut body = Dictionary::new();
        body.insert("teamId".to_string(), Value::String(team_id.clone()));

        let response = self.qh_send_request(&endpoint, Some(body)).await?;
        let response_data: AppGroupsResponse = plist::from_value(&Value::Dictionary(response))?;

        Ok(response_data)
    }

    pub async fn qh_add_app_group(
        &self,
        team_id: &String,
        name: &String,
        identifier: &String,
    ) -> Result<AppGroupResponse, Error> {
        let endpoint = developer_endpoint!("/QH65B2/ios/addApplicationGroup.action");

        let mut body = Dictionary::new();
        body.insert("teamId".to_string(), Value::String(team_id.clone()));
        body.insert("name".to_string(), Value::String(strip_invalid_chars(name)));
        body.insert("identifier".to_string(), Value::String(identifier.clone()));

        let response = self.qh_send_request(&endpoint, Some(body)).await?;
        let response_data: AppGroupResponse = plist::from_value(&Value::Dictionary(response))?;

        Ok(response_data)
    }

    pub async fn qh_ensure_app_group(
        &self,
        team_id: &String,
        name: &String,
        identifier: &String,
    ) -> Result<ApplicationGroup, Error> {
        let list = async || {
            let response = self.qh_list_app_groups(team_id).await?;
            Ok(response.application_group_list)
        };
        let create = async || {
            let response = self.qh_add_app_group(team_id, name, identifier).await?;
            Ok(response.application_group)
        };
        ensure_app_group(&self.app_groups, team_id, identifier, list, create).await
    }

    pub async fn qh_assign_app_group(
        &self,
        team_id: &String,
        app_id_id: &String,
        app_group_ids: &Vec<String>,
    ) -> Result<QHResponseMeta, Error> {
        let endpoint = developer_endpoint!("/QH65B2/ios/assignApplicationGroupToAppId.action");

        let mut body = Dictionary::new();
        body.insert("teamId".to_string(), Value::String(team_id.clone()));
        body.insert("appIdId".to_string(), Value::String(app_id_id.clone()));
        body.insert(
            "applicationGroups".to_string(),
            Value::Array(
                app_group_ids
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );

        let response = self.qh_send_request(&endpoint, Some(body)).await?;
        let response_data: QHResponseMeta = plist::from_value(&Value::Dictionary(response))?;

        Ok(response_data)
    }
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AppGroupsResponse {
    pub application_group_list: Vec<ApplicationGroup>,
    #[serde(flatten)]
    pub meta: QHResponseMeta,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AppGroupResponse {
    pub application_group: ApplicationGroup,
    #[serde(flatten)]
    pub meta: QHResponseMeta,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationGroup {
    pub application_group: String, // this is the actual identifier
    pub name: String,
    pub status: String,
    prefix: String,
    pub identifier: String, // this is the group.identifier
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// Apple's side: slow to answer, and refuses a group that exists.
    #[derive(Default)]
    struct Apple {
        groups: RefCell<Vec<String>>,
        listed: Cell<usize>,
    }

    impl Apple {
        async fn ensure(
            &self,
            known: &KnownAppGroups,
            identifier: &str,
        ) -> Result<ApplicationGroup, Error> {
            let list = async || {
                self.listed.set(self.listed.get() + 1);
                let groups = self.groups.borrow().iter().map(|id| group(id)).collect();
                tokio::task::yield_now().await;
                Ok(groups)
            };
            let create = async || {
                tokio::task::yield_now().await;
                let mut groups = self.groups.borrow_mut();
                if identifier == "group.taken" || groups.iter().any(|id| id == identifier) {
                    return Err(Error::DeveloperApi {
                        url: String::new(),
                        result_code: 35,
                        http_code: Some(200),
                        message: "not available".to_string(),
                    });
                }
                groups.push(identifier.to_string());
                Ok(group(identifier))
            };
            ensure_app_group(known, "TEAM", identifier, list, create).await
        }
    }

    fn group(identifier: &str) -> ApplicationGroup {
        ApplicationGroup {
            application_group: format!("id of {identifier}"),
            name: String::new(),
            status: String::new(),
            prefix: String::new(),
            identifier: identifier.to_string(),
        }
    }

    fn run(test: impl Future<Output = ()>) {
        tokio::runtime::Runtime::new().unwrap().block_on(test);
    }

    #[test]
    fn an_app_and_its_extensions_create_a_shared_group_once() {
        run(async {
            let (apple, known) = (Apple::default(), KnownAppGroups::default());
            let results = futures::future::join_all(
                ["group.a", "group.a", "group.b", "group.a"].map(|id| apple.ensure(&known, id)),
            )
            .await;
            for (result, id) in results.into_iter().zip(["a", "a", "b", "a"]) {
                assert_eq!(result.unwrap().application_group, format!("id of group.{id}"));
            }
            assert_eq!(apple.listed.get(), 1);
        });
    }

    #[test]
    fn a_group_another_install_created_meanwhile_is_used() {
        run(async {
            let (apple, known) = (Apple::default(), KnownAppGroups::default());
            apple.ensure(&known, "group.a").await.unwrap();
            apple.groups.borrow_mut().push("group.b".to_string());
            assert!(apple.ensure(&known, "group.b").await.is_ok());
            // Taken by another team: Apple's answer is passed on.
            assert!(matches!(
                apple.ensure(&known, "group.taken").await,
                Err(Error::DeveloperApi { .. })
            ));
        });
    }
}
