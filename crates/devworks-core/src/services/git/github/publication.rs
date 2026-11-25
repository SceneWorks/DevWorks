//! Exact GitHub observations and writes for release publishing and deployment.
use super::{Fault, GitHubClient, Method, Repository, Value, json};
use crate::ports::http::{HttpRequest, HttpResponse};
use crate::ports::secrets::Secret;
use crate::ports::storage::ApplicationStore;
use crate::protocol::provider::ArtifactRef;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Environment {
    pub id: u64,
    pub name: String,
    pub executor: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Release {
    pub id: u64,
    pub draft: bool,
    pub url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeploymentStatus {
    Pending,
    Succeeded,
    Failed,
}

pub(crate) struct Candidate<'a> {
    pub tag: &'a str,
    pub sha: &'a str,
    pub marker: &'a str,
    pub artifact_digest: &'a str,
    pub archive_id: Option<u64>,
}

fn id(value: &Value) -> Result<u64, Fault> {
    value["id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or(Fault::InvalidResponse)
}

fn prefix(repo: &Repository) -> String {
    format!("https://api.github.com/repos/{}", repo.full_name())
}

fn deployment_payload(value: &Value) -> Value {
    match value {
        Value::String(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
        value => value.clone(),
    }
}

fn publication_note(marker: &str) -> String {
    format!("<!-- DevWorks publication {marker} -->")
}

fn segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn decoded(response: &HttpResponse) -> Result<Value, Fault> {
    if !response.success() {
        return Err(Fault::Rejected(response.status));
    }
    serde_json::from_slice(&response.body).map_err(|_| Fault::InvalidResponse)
}

impl GitHubClient {
    fn publication_mutation(
        &self,
        token: Secret,
        method: Method,
        url: String,
        body: Value,
    ) -> Result<Value, Fault> {
        decoded(&self.request_with_token(method, url, Some(body), "2022-11-28", token)?)
    }

    pub(crate) fn actions_build_archive(
        &self,
        token: Secret,
        repo: &Repository,
        repo_id: u64,
        revision: &str,
        artifact_id: u64,
        maximum: usize,
    ) -> Result<(String, Vec<u8>), Fault> {
        let base = prefix(repo);
        let artifact_url = format!("{base}/actions/artifacts/{artifact_id}");
        let version = "2022-11-28";
        let read = |url| {
            decoded(&self.request_with_token(Method::Get, url, None, version, token.clone())?)
        };
        let artifact = read(artifact_url.clone())?;
        let run = &artifact["workflow_run"];
        let run_id = id(run)?;
        let name = artifact["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Fault::InvalidResponse)?;
        let bytes = artifact["size_in_bytes"]
            .as_u64()
            .and_then(|size| usize::try_from(size).ok())
            .filter(|size| *size > 0 && *size <= maximum)
            .ok_or(Fault::InvalidResponse)?;
        let digest = artifact["digest"]
            .as_str()
            .and_then(|s| s.strip_prefix("sha256:"))
            .filter(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or(Fault::InvalidResponse)?;
        if id(&artifact)? != artifact_id
            || artifact["expired"] != false
            || run["repository_id"] != repo_id
            || run["head_repository_id"] != repo_id
            || run["head_sha"] != revision
        {
            return Err(Fault::Ambiguous);
        }
        let workflow = read(format!("{base}/actions/runs/{run_id}"))?;
        if id(&workflow)? != run_id
            || workflow["repository"]["id"] != repo_id
            || workflow["head_repository"]["id"] != repo_id
            || workflow["head_sha"] != revision
            || workflow["status"] != "completed"
            || workflow["conclusion"] != "success"
        {
            return Err(Fault::Ambiguous);
        }
        let request = HttpRequest::get(format!("{artifact_url}/zip"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", version)
            .secret_header("Authorization", token);
        let redirect = self
            .http
            .send_with_headers(&request)
            .map_err(|_| Fault::Unavailable)?;
        let locations: Vec<_> = redirect.header_values("location").collect();
        let (302, [location]) = (redirect.response.status, locations.as_slice()) else {
            return Err(Fault::InvalidResponse);
        };
        let url = url::Url::parse(location).map_err(|_| Fault::InvalidResponse)?;
        let valid_host = url
            .host_str()
            .and_then(|host| host.strip_suffix(".blob.core.windows.net"))
            .and_then(|account| account.strip_prefix("productionresultssa"))
            .is_some_and(|shard| !shard.is_empty() && shard.bytes().all(|b| b.is_ascii_digit()));
        if !valid_host
            || url.scheme() != "https"
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_none()
        {
            return Err(Fault::InvalidResponse);
        }
        // The object store receives only its signed URL. GitHub credentials stay on api.github.com.
        let mut download = HttpRequest::get(url.as_str());
        download.max_response_bytes = bytes;
        let response = self.http.send(&download).map_err(|_| Fault::Unavailable)?;
        if response.status != 200
            || response.body.len() != bytes
            || crate::fingerprint::sha256_hex(&response.body) != digest
        {
            return Err(Fault::Ambiguous);
        }
        Ok((name.into(), response.body))
    }

    pub(crate) fn publication_repository(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        identity: u64,
    ) -> Result<bool, Fault> {
        let value = self.request(store, Method::Get, prefix(repo), None)?;
        Ok(id(&value)? == identity
            && value["full_name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(&repo.full_name()))
            && value["permissions"]["push"] == true
            && value["archived"] == false
            && value["disabled"] == false)
    }

    pub(crate) fn publication_environment(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        name: &str,
    ) -> Result<Environment, Fault> {
        let value = self.request(
            store,
            Method::Get,
            format!("{}/environments/{}", prefix(repo), segment(name)),
            None,
        )?;
        let id = id(&value)?;
        if value["name"] != name {
            return Err(Fault::InvalidResponse);
        }
        // A GitHub environment alone is not an executor. Administrators opt a consuming
        // deployment integration in by naming the identity that can attest to the installed bytes.
        let configured = self.request(
            store,
            Method::Get,
            format!(
                "{}/environments/{}/variables/DEVWORKS_DEPLOYMENT_EXECUTOR",
                prefix(repo),
                segment(name)
            ),
            None,
        )?;
        let executor = configured["value"]
            .as_str()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|id| *id > 0)
            .ok_or(Fault::InvalidResponse)?;
        if configured["name"] != "DEVWORKS_DEPLOYMENT_EXECUTOR" {
            return Err(Fault::InvalidResponse);
        }
        Ok(Environment {
            id,
            name: name.into(),
            executor,
        })
    }

    pub(crate) fn publication_tag(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        tag: &str,
    ) -> Result<Option<String>, Fault> {
        let response = self.request_version(
            store,
            Method::Get,
            format!("{}/git/ref/tags/{}", prefix(repo), segment(tag)),
            None,
            "2022-11-28",
        )?;
        if response.status == 404 {
            return Ok(None);
        }
        let value = decoded(&response)?;
        if value["ref"] != format!("refs/tags/{tag}") {
            return Err(Fault::InvalidResponse);
        }
        let mut object = value["object"].clone();
        for _ in 0..8 {
            let sha = object["sha"]
                .as_str()
                .filter(|sha| sha.len() == 40 && super::super::client::oid_ok(sha))
                .ok_or(Fault::InvalidResponse)?;
            match object["type"].as_str() {
                Some("commit") => return Ok(Some(sha.into())),
                Some("tag") => {
                    let tag = self.request(
                        store,
                        Method::Get,
                        format!("{}/git/tags/{sha}", prefix(repo)),
                        None,
                    )?;
                    if tag["sha"] != sha {
                        return Err(Fault::InvalidResponse);
                    }
                    object = tag["object"].clone();
                }
                _ => return Err(Fault::InvalidResponse),
            }
        }
        Err(Fault::Ambiguous)
    }

    pub(crate) fn create_publication_tag(
        &self,
        token: Secret,
        repo: &Repository,
        candidate: &Candidate<'_>,
    ) -> Result<(), Fault> {
        let value = self.publication_mutation(
            token,
            Method::Post,
            format!("{}/git/refs", prefix(repo)),
            json!({"ref":format!("refs/tags/{}",candidate.tag),"sha":candidate.sha}),
        )?;
        if value["ref"] == format!("refs/tags/{}", candidate.tag)
            && value["object"]["type"] == "commit"
            && value["object"]["sha"] == candidate.sha
        {
            Ok(())
        } else {
            Err(Fault::Ambiguous)
        }
    }

    fn release_row(
        repo: &Repository,
        value: &Value,
        candidate: &Candidate<'_>,
    ) -> Result<Release, Fault> {
        let identifier = id(value)?;
        let draft = value["draft"].as_bool().ok_or(Fault::InvalidResponse)?;
        let url = if draft {
            format!("https://github.com/{}/releases", repo.full_name())
        } else {
            format!(
                "https://github.com/{}/releases/tag/{}",
                repo.full_name(),
                segment(candidate.tag)
            )
        };
        let note = publication_note(candidate.marker);
        if value["tag_name"] != candidate.tag
            || !value["body"]
                .as_str()
                .is_some_and(|body| body.lines().any(|line| line == note))
        {
            return Err(Fault::Ambiguous);
        }
        Ok(Release {
            id: identifier,
            draft,
            url,
        })
    }

    pub(crate) fn find_publication_release(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        candidate: &Candidate<'_>,
    ) -> Result<Option<Release>, Fault> {
        let mut existing = None;
        for page in 1..=100 {
            let value = self.request(
                store,
                Method::Get,
                format!("{}/releases?per_page=100&page={page}", prefix(repo)),
                None,
            )?;
            let rows = value.as_array().ok_or(Fault::InvalidResponse)?;
            for row in rows.iter().filter(|row| row["tag_name"] == candidate.tag) {
                if existing
                    .replace(Self::release_row(repo, row, candidate)?)
                    .is_some()
                {
                    return Err(Fault::Ambiguous);
                }
            }
            if rows.len() < 100 {
                return Ok(existing);
            }
        }
        Err(Fault::Ambiguous)
    }

    pub(crate) fn create_publication_draft(
        &self,
        token: Secret,
        repo: &Repository,
        candidate: &Candidate<'_>,
    ) -> Result<Release, Fault> {
        let value = self.publication_mutation(
            token,
            Method::Post,
            format!("{}/releases", prefix(repo)),
            json!({"tag_name":candidate.tag,"target_commitish":candidate.sha,"name":candidate.tag,
                        "body":publication_note(candidate.marker),"draft":true}),
        )?;
        let release = Self::release_row(repo, &value, candidate)?;
        if !release.draft {
            return Err(Fault::Ambiguous);
        }
        Ok(release)
    }

    pub(crate) fn publish_release(
        &self,
        token: Secret,
        repo: &Repository,
        release: u64,
        candidate: &Candidate<'_>,
    ) -> Result<Release, Fault> {
        let value = self.publication_mutation(
            token,
            Method::Patch,
            format!("{}/releases/{release}", prefix(repo)),
            json!({"draft":false}),
        )?;
        let result = Self::release_row(repo, &value, candidate)?;
        if result.id != release || result.draft {
            return Err(Fault::Ambiguous);
        }
        Ok(result)
    }

    fn verify_asset(value: &Value, name: &str, artifact: &ArtifactRef) -> Result<u64, Fault> {
        if value["name"] != name
            || value["state"] != "uploaded"
            || value["size"].as_i64() != Some(artifact.byte_length.get())
            || value["digest"] != format!("sha256:{}", artifact.sha256.as_str())
        {
            return Err(Fault::Ambiguous);
        }
        id(value)
    }

    pub(crate) fn publication_asset(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        release: u64,
        name: &str,
        artifact: &ArtifactRef,
    ) -> Result<Option<u64>, Fault> {
        let mut asset = None;
        for page in 1..=100 {
            let value = self.request(
                store,
                Method::Get,
                format!(
                    "{}/releases/{release}/assets?per_page=100&page={page}",
                    prefix(repo)
                ),
                None,
            )?;
            let assets = value.as_array().ok_or(Fault::InvalidResponse)?;
            for row in assets {
                if asset
                    .replace(Self::verify_asset(row, name, artifact)?)
                    .is_some()
                {
                    return Err(Fault::Ambiguous);
                }
            }
            if assets.len() < 100 {
                return Ok(asset);
            }
        }
        Err(Fault::Ambiguous)
    }

    pub(crate) fn upload_publication_asset(
        &self,
        token: Secret,
        repo: &Repository,
        release: u64,
        name: &str,
        artifact: &ArtifactRef,
        bytes: Vec<u8>,
    ) -> Result<u64, Fault> {
        let mut request = HttpRequest::post(
            format!(
                "https://uploads.github.com/repos/{}/releases/{release}/assets?name={}",
                repo.full_name(),
                segment(name)
            ),
            "application/octet-stream",
            bytes,
        )
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .secret_header("Authorization", token);
        request.max_response_bytes = 512 * 1024;
        request.timeout_ms = 120_000;
        let response = self.http.send(&request).map_err(|_| Fault::Ambiguous)?;
        Self::verify_asset(&decoded(&response)?, name, artifact)
    }

    pub(crate) fn publication_deployment(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        environment: &Environment,
        candidate: &Candidate<'_>,
    ) -> Result<Option<u64>, Fault> {
        let mut result = None;
        for page in 1..=100 {
            let value = self.request(
                store,
                Method::Get,
                format!(
                    "{}/deployments?sha={}&environment={}&per_page=100&page={page}",
                    prefix(repo),
                    candidate.sha,
                    segment(&environment.name)
                ),
                None,
            )?;
            let rows = value.as_array().ok_or(Fault::InvalidResponse)?;
            for value in rows.iter().filter(|row| {
                deployment_payload(&row["payload"])["devworksDelivery"] == candidate.marker
            }) {
                let identifier = Self::deployment_row(value, environment, candidate)?;
                if result.replace(identifier).is_some() {
                    return Err(Fault::Ambiguous);
                }
            }
            if rows.len() < 100 {
                return Ok(result);
            }
        }
        Err(Fault::Ambiguous)
    }

    fn deployment_row(
        value: &Value,
        environment: &Environment,
        candidate: &Candidate<'_>,
    ) -> Result<u64, Fault> {
        let payload = deployment_payload(&value["payload"]);
        if value["sha"] != candidate.sha
            || value["environment"] != environment.name
            || payload["devworksDelivery"] != candidate.marker
            || payload["artifactSha256"] != candidate.artifact_digest
            || payload["version"] != candidate.tag
            || payload["actionsArtifactId"].as_u64() != candidate.archive_id
        {
            return Err(Fault::Ambiguous);
        }
        id(value)
    }

    pub(crate) fn create_publication_deployment(
        &self,
        token: Secret,
        repo: &Repository,
        environment: &Environment,
        candidate: &Candidate<'_>,
    ) -> Result<u64, Fault> {
        let archive = candidate.archive_id.ok_or(Fault::InvalidResponse)?;
        let value = self.publication_mutation(token,Method::Post,format!("{}/deployments",prefix(repo)),
            json!({"ref":candidate.sha,"environment":environment.name,"auto_merge":false,
                "payload":{"devworksDelivery":candidate.marker,"artifactSha256":candidate.artifact_digest,"version":candidate.tag,"actionsArtifactId":archive}}))?;
        Self::deployment_row(&value, environment, candidate)
    }

    pub(crate) fn publication_status(
        &self,
        store: &dyn ApplicationStore,
        repo: &Repository,
        deployment: u64,
        environment: &Environment,
        artifact_digest: &str,
    ) -> Result<DeploymentStatus, Fault> {
        let value = self.request(
            store,
            Method::Get,
            format!(
                "{}/deployments/{deployment}/statuses?per_page=1",
                prefix(repo)
            ),
            None,
        )?;
        let rows = value.as_array().ok_or(Fault::InvalidResponse)?;
        let Some(row) = rows.first() else {
            return Ok(DeploymentStatus::Pending);
        };
        let url = format!("{}/deployments/{deployment}", prefix(repo));
        if row["deployment_url"] != url || row["environment"] != environment.name {
            return Err(Fault::Ambiguous);
        }
        match row["state"].as_str() {
            Some("success" | "failure" | "error") => {
                let expected = format!("DevWorks artifact sha256 {artifact_digest}");
                if row["creator"]["id"] != environment.executor || row["description"] != expected {
                    return Err(Fault::Ambiguous);
                }
                Ok(if row["state"] == "success" {
                    DeploymentStatus::Succeeded
                } else {
                    DeploymentStatus::Failed
                })
            }
            Some("queued" | "pending" | "in_progress" | "inactive") => {
                Ok(DeploymentStatus::Pending)
            }
            _ => Err(Fault::InvalidResponse),
        }
    }
}
