//! Addresses of the model APIs.

use harness_types::UsageBillingProfile;

/// What a model API serves below its version root.
const RESOURCES: [&str; 4] = ["messages", "responses", "chat/completions", "models"];

/// The address of `resource` on the server of a provider, whose settings name the service root, the version root
/// (`…/v1`) or the full address of one of its resources. A query string stays at the end.
pub fn resolve_v1_endpoint(base_url: &str, resource: &str) -> String {
    let base_url = base_url.trim();
    let (address, query) = base_url.split_at(base_url.find(['?', '#']).unwrap_or(base_url.len()));
    let address = address.trim_end_matches('/');
    let host_at = address.find("://").map_or(0, |at| at + "://".len());
    let path_at = address[host_at..].find('/').map_or(address.len(), |at| host_at + at);
    let (origin, path) = address.split_at(path_at);
    let beside = RESOURCES.iter().find_map(|known| path.strip_suffix(known)?.strip_suffix('/'));
    let (root, version) = match beside {
        Some(root) => (root, ""),
        None if path.ends_with("/v1") => (path, ""),
        None => (path, "/v1"),
    };
    format!("{origin}{root}{version}/{}{query}", resource.trim_start_matches('/'))
}

/// Who bills the requests to an endpoint. Only the exact addresses of OpenAI and Anthropic count: a compatible
/// protocol, a familiar model name or a provider id say nothing about the price.
pub fn direct_usage_billing_profile(kind: &str, base_url: &str) -> UsageBillingProfile {
    let (resource, official, profile) = match kind {
        "responses" => ("responses", "https://api.openai.com/v1/responses", UsageBillingProfile::OpenAiApi),
        "anthropic" => ("messages", "https://api.anthropic.com/v1/messages", UsageBillingProfile::AnthropicApi),
        _ => return UsageBillingProfile::Unknown,
    };
    match reqwest::Url::parse(&resolve_v1_endpoint(base_url, resource)) {
        Ok(url) if url.as_str() == official => profile,
        _ => UsageBillingProfile::Unknown,
    }
}

pub(crate) fn is_openai_api(base_url: &str) -> bool {
    direct_usage_billing_profile("responses", base_url) == UsageBillingProfile::OpenAiApi
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resource_is_found_from_every_way_to_name_a_server() {
        for (base_url, version_root) in [
            ("https://example.test", "https://example.test/v1"),
            (" https://example.test/v1/ ", "https://example.test/v1"),
            ("https://example.test/proxy/", "https://example.test/proxy/v1"),
            ("https://example.test/proxy/v1/messages", "https://example.test/proxy/v1"),
            ("https://example.test/proxy/v1/responses/", "https://example.test/proxy/v1"),
            ("https://example.test/v1/chat/completions", "https://example.test/v1"),
            ("https://example.test/v1/models", "https://example.test/v1"),
            ("https://example.test/openai/chat/completions", "https://example.test/openai"),
            ("https://models", "https://models/v1"),
        ] {
            for resource in RESOURCES {
                assert_eq!(resolve_v1_endpoint(base_url, resource), format!("{version_root}/{resource}"), "{base_url}");
            }
        }
    }

    #[test]
    fn a_query_string_stays_behind_the_resource() {
        for base_url in [
            "https://example.test?tenant=a/b",
            "https://example.test/v1/?tenant=a/b",
            "https://example.test/v1/messages?tenant=a/b",
        ] {
            assert_eq!(resolve_v1_endpoint(base_url, "models"), "https://example.test/v1/models?tenant=a/b");
        }
    }

    #[test]
    fn billing_profile_requires_the_canonical_first_party_endpoint() {
        use UsageBillingProfile::*;
        assert_eq!(direct_usage_billing_profile("responses", "https://api.openai.com/v1"), OpenAiApi);
        assert_eq!(direct_usage_billing_profile("anthropic", "https://api.anthropic.com"), AnthropicApi);
        for (kind, endpoint) in [
            ("responses", "https://relay.example/v1"),
            ("responses", "https://api.openai.com.relay.example/v1"),
            ("responses", "https://api.openai.com:8443/v1"),
            ("responses", "https://api.openai.com/private/v1/responses"),
            ("responses", "https://api.openai.com/v1/responses?charge=custom"),
            ("responses", "https://user:secret@api.openai.com/v1"),
            ("responses", "https://api.openai.com/v1#fragment"),
            ("responses", "http://api.openai.com/v1"),
            ("chatgpt", "https://api.openai.com/v1"),
            ("claude-bridge", "https://api.anthropic.com"),
        ] {
            assert_eq!(direct_usage_billing_profile(kind, endpoint), Unknown, "{kind}: {endpoint}");
        }
    }
}
