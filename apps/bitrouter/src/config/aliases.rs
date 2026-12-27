//! Other names under which the registry publishes a model.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// Registry `data.model_aliases`: another name to the current canonical name.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModelAliases(BTreeMap<String, String>);

impl ModelAliases {
    /// Read the admitted document; a registry without aliases yields none.
    pub(crate) fn from_document(document: &registry_json::Value) -> Self {
        Self(
            document["data"]["model_aliases"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(alias, name)| Some((alias.clone(), name.as_str()?.to_owned())))
                .collect(),
        )
    }

    /// The canonical name that `name` is another name for.
    pub(crate) fn canonical(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Whether two selectors name one model, with the same provider if any.
    pub(crate) fn same_model(&self, a: &str, b: &str) -> bool {
        self.selector(a) == self.selector(b)
    }

    fn selector<'a>(&'a self, selector: &'a str) -> Cow<'a, str> {
        if let Some(name) = self.canonical(selector) {
            return name.into();
        }
        selector
            .split_once(':')
            .and_then(|(provider, model)| {
                Some(format!("{provider}:{}", self.canonical(model)?).into())
            })
            .unwrap_or(selector.into())
    }
}
