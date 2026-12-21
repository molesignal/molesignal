// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 动态字段遮掩：流级覆盖优先，全局规则按顺序首条命中。

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use domain::{
    masking::{
        EffectiveFieldMasking, EffectiveFieldMaskingEntry, FieldMaskingAlgorithm,
        FieldMaskingProvider, FieldMaskingRule, FieldMaskingRuleRepository, FieldMaskingSource,
        ResultMasks,
    },
    metrics::{
        PROMETHEUS_EXEMPLAR_LABELS_FIELD, PROMETHEUS_EXEMPLAR_VALUE_FIELD,
        PrometheusExemplarQueryResult,
    },
    query::{QueryLanguage, QueryRequest, QueryResult},
    stream::{StreamDefinition, StreamRepository, StreamSettings, StreamType},
};
use kernel::{Result, ids::Id};
use postgres::cipher::CipherRootKey;
use query_language::extract_referenced_tables;

use crate::infra::query::current_views;

mod aliases;
mod output;
mod results;
mod value;

use aliases::propagate_derived_algorithms;
use output::mask_label_set;
use value::mask_value;

pub struct FieldMaskingService {
    rules: Arc<dyn FieldMaskingRuleRepository>,
    streams: Arc<dyn StreamRepository>,
    root_key: CipherRootKey,
}

impl FieldMaskingService {
    pub fn new(
        rules: Arc<dyn FieldMaskingRuleRepository>,
        streams: Arc<dyn StreamRepository>,
        root_key: CipherRootKey,
    ) -> Self {
        Self {
            rules,
            streams,
            root_key,
        }
    }

    async fn effective_for_definition(
        &self,
        definition: &StreamDefinition,
        rules: &[FieldMaskingRule],
    ) -> Result<EffectiveFieldMasking> {
        let settings = self.streams.get_settings(&definition.id).await?;

        Ok(resolve_effective(
            definition,
            &settings.field_masking,
            rules,
        ))
    }

    /// The streams whose rows the request shows, each with its settings.
    async fn query_definitions(
        &self,
        request: &QueryRequest,
    ) -> Result<Vec<(StreamDefinition, StreamSettings)>> {
        let mut definitions = Vec::new();

        // A hint that names a current-version view is about the stream the view is made of.
        let primary_name: Option<&str> = request
            .stream
            .as_ref()
            .map(|hint| current_views::base_stream(&hint.name).unwrap_or(hint.name.as_str()));

        if let (Some(hint), Some(name)) = (&request.stream, primary_name) {
            definitions.push(
                self.streams
                    .get_with_settings(&request.org_id, name, hint.stream_type)
                    .await?,
            );
        }

        if request.language != QueryLanguage::Sql {
            return Ok(definitions);
        }

        // The stream hint is an optimizer hint supplied by the client, not a security
        // boundary. Always inspect every SQL base table as well, otherwise a caller
        // could point the hint at an unmasked stream while selecting a protected one.
        //
        // A current-version view shows the rows of the stream it is made of, so it is masked as
        // that stream; the statement that only mentions it somewhere the extractor does not look
        // is masked the same.
        let mut names = extract_referenced_tables(&request.statement)?
            .into_iter()
            .map(|table| current_views::base_stream(&table.name).map_or(table.name, str::to_string))
            .collect::<HashSet<_>>();

        names.extend(
            current_views::mentioned(&request.statement)
                .into_iter()
                .map(|view| view.base().to_string()),
        );

        // The primary table is read as the checked hint names it. Only other tables need the
        // organization's streams, to find what each name means.
        names.retain(|name| primary_name != Some(name.as_str()));

        if names.is_empty() {
            return Ok(definitions);
        }

        let catalog = self.streams.list(&request.org_id).await?;

        for name in names {
            // 与 SQL join planner 的类型解析顺序保持一致；primary table 则始终使用
            // 已校验的 stream hint。这样同名 metrics/logs 不会彼此污染遮掩策略。
            if let Some(definition) = catalog
                .iter()
                .filter(|definition| definition.name == name)
                .filter_map(|definition| {
                    sql_join_stream_type_rank(definition.stream_type).map(|rank| (rank, definition))
                })
                .min_by_key(|(rank, _)| *rank)
                .map(|(_, definition)| definition.clone())
            {
                let settings = self.streams.get_settings(&definition.id).await?;
                definitions.push((definition, settings));
            }
        }

        Ok(definitions)
    }

    async fn algorithms_for_request(
        &self,
        request: &QueryRequest,
    ) -> Result<HashMap<String, FieldMaskingAlgorithm>> {
        if request.language == QueryLanguage::Promql {
            return Ok(HashMap::new());
        }

        let (definitions, rules) = futures::try_join!(
            self.query_definitions(request),
            self.rules.list(&request.org_id),
        )?;

        let mut algorithms = HashMap::new();

        for (definition, settings) in &definitions {
            if definition.stream_type == StreamType::METRICS {
                continue;
            }

            let effective = resolve_effective(definition, &settings.field_masking, &rules);

            for field in effective.fields.into_iter().filter(|field| field.masked) {
                if let Some(algorithm) = field.algorithm {
                    insert_algorithm(
                        &mut algorithms,
                        normalize_identifier(&field.field),
                        algorithm,
                    );
                }
            }
        }

        propagate_derived_algorithms(request, &mut algorithms)?;
        Ok(algorithms)
    }
}

fn sql_join_stream_type_rank(stream_type: StreamType) -> Option<u8> {
    match stream_type {
        StreamType::LOGS => Some(0),
        StreamType::METRICS => Some(1),
        StreamType::TRACES => Some(2),
        StreamType::EXTEND => Some(3),
        StreamType::PROFILES => None,
        _ => None,
    }
}

fn resolve_effective(
    definition: &StreamDefinition,
    stream_overrides: &[domain::masking::FieldMaskingOverride],
    rules: &[FieldMaskingRule],
) -> EffectiveFieldMasking {
    if definition.stream_type == StreamType::METRICS {
        return EffectiveFieldMasking {
            stream_id: definition.id.clone(),
            fields: definition
                .schema
                .fields
                .iter()
                .map(|field| EffectiveFieldMaskingEntry {
                    field: field.name.clone(),
                    masked: false,
                    source: FieldMaskingSource::None,
                    algorithm: None,
                    rule_id: None,
                    rule_name: None,
                    inherited_algorithm: None,
                    inherited_rule_id: None,
                    inherited_rule_name: None,
                })
                .collect(),
        };
    }

    let overrides = stream_overrides
        .iter()
        .map(|item| (item.field.as_str(), item))
        .collect::<HashMap<_, _>>();

    let fields = definition
        .schema
        .fields
        .iter()
        .map(|field| {
            let inherited = rules.iter().find(|rule| {
                rule_matches(rule, &field.name, &definition.name, definition.stream_type)
            });

            if let Some(overridden) = overrides.get(field.name.as_str()) {
                return EffectiveFieldMaskingEntry {
                    field: field.name.clone(),
                    masked: overridden.algorithm.is_some(),
                    source: FieldMaskingSource::Stream,
                    algorithm: overridden.algorithm.clone(),
                    rule_id: None,
                    rule_name: None,
                    inherited_algorithm: inherited.map(|rule| rule.algorithm.clone()),
                    inherited_rule_id: inherited.map(|rule| rule.id.clone()),
                    inherited_rule_name: inherited.map(|rule| rule.name.clone()),
                };
            }

            if let Some(rule) = inherited {
                return EffectiveFieldMaskingEntry {
                    field: field.name.clone(),
                    masked: true,
                    source: FieldMaskingSource::Global,
                    algorithm: Some(rule.algorithm.clone()),
                    rule_id: Some(rule.id.clone()),
                    rule_name: Some(rule.name.clone()),
                    inherited_algorithm: Some(rule.algorithm.clone()),
                    inherited_rule_id: Some(rule.id.clone()),
                    inherited_rule_name: Some(rule.name.clone()),
                };
            }

            EffectiveFieldMaskingEntry {
                field: field.name.clone(),
                masked: false,
                source: FieldMaskingSource::None,
                algorithm: None,
                rule_id: None,
                rule_name: None,
                inherited_algorithm: None,
                inherited_rule_id: None,
                inherited_rule_name: None,
            }
        })
        .collect();

    EffectiveFieldMasking {
        stream_id: definition.id.clone(),
        fields,
    }
}

#[async_trait]
impl FieldMaskingProvider for FieldMaskingService {
    async fn effective_for_stream(
        &self,
        org_id: &Id,
        stream_id: &Id,
    ) -> Result<EffectiveFieldMasking> {
        let definition = self.streams.get_by_id(stream_id).await?;

        if &definition.org_id != org_id {
            return Err(kernel::Error::not_found("stream"));
        }

        if definition.stream_type == StreamType::METRICS {
            return Ok(resolve_effective(&definition, &[], &[]));
        }

        let rules = self.rules.list(org_id).await?;
        self.effective_for_definition(&definition, &rules).await
    }

    async fn mask_result(&self, request: &QueryRequest, result: &mut QueryResult) -> Result<()> {
        if result.rows.is_empty() || result.columns.is_empty() {
            return Ok(());
        }

        if let Some(masks) = self.column_masks(request, &result.columns).await? {
            masks.apply(&mut result.rows);
        }

        Ok(())
    }

    async fn result_masks(
        &self,
        request: &QueryRequest,
        columns: &[String],
    ) -> Result<Option<Arc<dyn ResultMasks>>> {
        let masks = self.column_masks(request, columns).await?;

        Ok(masks.map(|masks| Arc::new(masks) as Arc<dyn ResultMasks>))
    }

    async fn mask_exemplars(
        &self,
        request: &QueryRequest,
        result: &mut PrometheusExemplarQueryResult,
    ) -> Result<()> {
        let algorithms = self.algorithms_for_request(request).await?;

        if [
            "value",
            "_timestamp",
            PROMETHEUS_EXEMPLAR_VALUE_FIELD,
            PROMETHEUS_EXEMPLAR_LABELS_FIELD,
        ]
        .iter()
        .any(|field| algorithms.contains_key(*field))
        {
            return Err(kernel::Error::forbidden(
                "masked exemplar value, timestamp, or label container cannot be represented by the Prometheus API",
            ));
        }

        for series in &mut result.series {
            mask_label_set(
                &mut series.series_labels,
                &algorithms,
                &self.root_key,
                &request.org_id,
            );

            for exemplar in &mut series.exemplars {
                mask_label_set(
                    &mut exemplar.labels,
                    &algorithms,
                    &self.root_key,
                    &request.org_id,
                );
            }
        }

        Ok(())
    }
}

fn rule_matches(
    rule: &FieldMaskingRule,
    field: &str,
    stream: &str,
    stream_type: domain::stream::StreamType,
) -> bool {
    rule.enabled
        && wildcard_matches(&rule.field_pattern, field)
        && rule
            .stream_pattern
            .as_deref()
            .is_none_or(|pattern| wildcard_matches(pattern, stream))
        && rule
            .stream_type
            .is_none_or(|expected| expected == stream_type)
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let value = value.chars().collect::<Vec<_>>();
    let mut previous = vec![false; value.len() + 1];
    previous[0] = true;

    for token in pattern {
        let mut current = vec![false; value.len() + 1];

        if token == '*' {
            current[0] = previous[0];
        }

        for index in 1..=value.len() {
            current[index] = match token {
                '*' => previous[index] || current[index - 1],
                '?' => previous[index - 1],
                literal => previous[index - 1] && literal == value[index - 1],
            };
        }

        previous = current;
    }

    previous[value.len()]
}

fn normalize_identifier(value: &str) -> String {
    value
        .rsplit('.')
        .next()
        .unwrap_or(value)
        .trim_matches(['"', '`'])
        .to_ascii_lowercase()
}

fn insert_algorithm(
    algorithms: &mut HashMap<String, FieldMaskingAlgorithm>,
    field: String,
    algorithm: FieldMaskingAlgorithm,
) {
    algorithms
        .entry(field)
        .and_modify(|existing| {
            if existing != &algorithm {
                *existing = FieldMaskingAlgorithm::default();
            }
        })
        .or_insert(algorithm);
}

#[cfg(test)]
mod tests {
    use domain::{
        masking::FieldMaskingOverride,
        stream::{FieldDef, FieldType, Schema, StreamIndexType},
    };

    use super::{aliases::sensitive_columns, value::mask_text, *};

    fn masking_definition() -> StreamDefinition {
        StreamDefinition {
            id: Id::from_string("stream"),
            org_id: Id::from_string("org"),
            name: "customers".into(),
            stream_type: StreamType::LOGS,
            schema: Schema {
                fields: ["email", "token", "untouched"]
                    .into_iter()
                    .map(|name| FieldDef {
                        name: name.into(),
                        data_type: FieldType::Utf8,
                        nullable: true,
                        index_type: StreamIndexType::None,
                        encrypted: false,
                    })
                    .collect(),
            },
            retention: None,
            created_at: kernel::time::TimestampMicros(1),
            updated_at: kernel::time::TimestampMicros(1),
        }
    }

    fn masking_rule(
        id: &str,
        name: &str,
        field: &str,
        algorithm: FieldMaskingAlgorithm,
    ) -> FieldMaskingRule {
        FieldMaskingRule {
            id: Id::from_string(id),
            org_id: Id::from_string("org"),
            name: name.into(),
            priority: 0,
            enabled: true,
            field_pattern: field.into(),
            stream_pattern: None,
            stream_type: None,
            algorithm,
            created_at: kernel::time::TimestampMicros(1),
            updated_at: kernel::time::TimestampMicros(1),
        }
    }

    #[test]
    fn stream_override_wins_and_global_rules_use_first_match() {
        let definition = masking_definition();
        let first = masking_rule(
            "first",
            "first email",
            "email",
            FieldMaskingAlgorithm::default(),
        );
        let second = masking_rule(
            "second",
            "second email",
            "email",
            FieldMaskingAlgorithm::Hash,
        );
        let token = masking_rule(
            "token-rule",
            "token fallback",
            "token",
            FieldMaskingAlgorithm::default(),
        );
        let rules = vec![first, second, token];

        let inherited = resolve_effective(&definition, &[], &rules);
        let email = &inherited.fields[0];
        assert_eq!(email.source, FieldMaskingSource::Global);
        assert_eq!(
            email.rule_id.as_ref().map(|id| id.0.as_str()),
            Some("first")
        );

        let overridden = resolve_effective(
            &definition,
            &[
                FieldMaskingOverride {
                    field: "email".into(),
                    algorithm: None,
                },
                FieldMaskingOverride {
                    field: "token".into(),
                    algorithm: Some(FieldMaskingAlgorithm::Hash),
                },
            ],
            &rules,
        );
        assert!(!overridden.fields[0].masked);
        assert_eq!(overridden.fields[0].source, FieldMaskingSource::Stream);
        assert!(overridden.fields[0].inherited_algorithm.is_some());
        assert!(overridden.fields[1].masked);
        assert_eq!(
            overridden.fields[1].algorithm,
            Some(FieldMaskingAlgorithm::Hash)
        );
        assert_eq!(overridden.fields[2].source, FieldMaskingSource::None);
    }

    #[test]
    fn metrics_never_have_effective_field_masking() {
        let mut definition = masking_definition();
        definition.stream_type = StreamType::METRICS;
        let rules = vec![masking_rule(
            "all",
            "all fields",
            "*",
            FieldMaskingAlgorithm::Hash,
        )];
        let effective = resolve_effective(
            &definition,
            &[FieldMaskingOverride {
                field: "email".into(),
                algorithm: Some(FieldMaskingAlgorithm::default()),
            }],
            &rules,
        );
        assert!(effective.fields.iter().all(|field| !field.masked));
        assert!(
            effective
                .fields
                .iter()
                .all(|field| field.source == FieldMaskingSource::None)
        );
    }

    #[test]
    fn glob_supports_exact_star_and_question_mark() {
        assert!(wildcard_matches("email", "email"));
        assert!(wildcard_matches("user.*", "user.email"));
        assert!(wildcard_matches("ip_?", "ip_v"));
        assert!(!wildcard_matches("email", "user.email"));
    }

    #[test]
    fn algorithms_mask_unicode_by_character() {
        assert!(
            FieldMaskingAlgorithm::Range {
                start: 1,
                end: 1,
                replacement: "***".into(),
            }
            .validate()
            .is_err()
        );
        assert_eq!(
            mask_text(
                "用户alice",
                &FieldMaskingAlgorithm::Range {
                    start: 1,
                    end: 3,
                    replacement: "***".into(),
                }
            ),
            "用***lice"
        );
        assert_eq!(
            mask_text(
                "short",
                &FieldMaskingAlgorithm::Range {
                    start: 20,
                    end: 21,
                    replacement: "***".into(),
                }
            ),
            "***"
        );
        assert_eq!(
            mask_text(
                "用户alice",
                &FieldMaskingAlgorithm::Inner {
                    prefix_chars: 1,
                    suffix_chars: 2,
                    replacement: "***".into(),
                }
            ),
            "用***ce"
        );
        assert_eq!(
            mask_text(
                "123456",
                &FieldMaskingAlgorithm::Outer {
                    start: 2,
                    end: 4,
                    replacement: "*".into(),
                }
            ),
            "*34*"
        );
    }

    #[test]
    fn derived_alias_inherits_sensitive_dependency() {
        let request = QueryRequest {
            org_id: Id::from_string("org"),
            language: QueryLanguage::Sql,
            statement:
                "WITH x AS (SELECT LOWER(email) AS normalized FROM users) SELECT normalized FROM x"
                    .into(),
            time_range: kernel::time::TimeRange::new(
                kernel::time::TimestampMicros(0),
                kernel::time::TimestampMicros(1),
            ),
            stream: None,
            limit: None,
            step: None,
            federation_clusters: Vec::new(),
        };
        let algorithms = HashMap::from([("email".into(), FieldMaskingAlgorithm::default())]);
        let mut algorithms = algorithms;
        propagate_derived_algorithms(&request, &mut algorithms).unwrap();
        assert!(sensitive_columns(&["normalized".into()], &algorithms).contains_key(&0));
    }

    #[test]
    fn promql_derived_label_inherits_sensitive_dependency() {
        let request = QueryRequest {
            org_id: Id::from_string("org"),
            language: QueryLanguage::Promql,
            statement: r#"label_join(requests_total, "identity", "/", "email", "region")"#.into(),
            time_range: kernel::time::TimeRange::new(
                kernel::time::TimestampMicros(0),
                kernel::time::TimestampMicros(1),
            ),
            stream: None,
            limit: None,
            step: None,
            federation_clusters: Vec::new(),
        };
        let mut algorithms = HashMap::from([("email".into(), FieldMaskingAlgorithm::default())]);
        propagate_derived_algorithms(&request, &mut algorithms).unwrap();
        assert!(sensitive_columns(&["identity".into()], &algorithms).contains_key(&0));
    }

    struct Streams(Vec<StreamDefinition>);

    #[async_trait]
    impl StreamRepository for Streams {
        async fn create(&self, definition: StreamDefinition) -> Result<StreamDefinition> {
            Ok(definition)
        }

        async fn update_schema(&self, _: &Id, _: domain::stream::Schema) -> Result<()> {
            Ok(())
        }

        async fn get(
            &self,
            _: &Id,
            name: &str,
            stream_type: StreamType,
        ) -> Result<StreamDefinition> {
            self.0
                .iter()
                .find(|definition| definition.name == name && definition.stream_type == stream_type)
                .cloned()
                .ok_or_else(|| kernel::Error::not_found("stream"))
        }

        async fn list(&self, _: &Id) -> Result<Vec<StreamDefinition>> {
            Ok(self.0.clone())
        }

        async fn delete(&self, _: &Id) -> Result<()> {
            Ok(())
        }
    }

    struct Rules(Vec<FieldMaskingRule>);

    #[async_trait]
    impl FieldMaskingRuleRepository for Rules {
        async fn list(&self, _: &Id) -> Result<Vec<FieldMaskingRule>> {
            Ok(self.0.clone())
        }

        async fn create(&self, rule: FieldMaskingRule) -> Result<FieldMaskingRule> {
            Ok(rule)
        }

        async fn update(&self, rule: FieldMaskingRule) -> Result<FieldMaskingRule> {
            Ok(rule)
        }

        async fn delete(&self, _: &Id, _: &Id) -> Result<()> {
            Ok(())
        }

        async fn reorder(&self, _: &Id, _: &[Id], _: kernel::time::TimestampMicros) -> Result<()> {
            Ok(())
        }
    }

    /// A service over `rum_views`, whose `email` is masked, and an `app` stream that has no such field.
    fn service_over_views() -> FieldMaskingService {
        let mut views = masking_definition();
        views.id = Id::from_string("views");
        views.name = "rum_views".into();

        let mut app = masking_definition();
        app.id = Id::from_string("app");
        app.name = "app".into();
        app.schema.fields.retain(|field| field.name != "email");

        FieldMaskingService::new(
            Arc::new(Rules(vec![masking_rule(
                "email",
                "email",
                "email",
                FieldMaskingAlgorithm::default(),
            )])),
            Arc::new(Streams(vec![views, app])),
            CipherRootKey::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap(),
        )
    }

    fn request(statement: &str, hint: &str) -> QueryRequest {
        QueryRequest {
            org_id: Id::from_string("org"),
            language: QueryLanguage::Sql,
            statement: statement.into(),
            time_range: kernel::time::TimeRange::new(
                kernel::time::TimestampMicros(0),
                kernel::time::TimestampMicros(1),
            ),
            stream: Some(domain::query::StreamHint {
                name: hint.into(),
                stream_type: StreamType::LOGS,
            }),
            limit: None,
            step: None,
            federation_clusters: Vec::new(),
        }
    }

    // The hint is the client's to choose, so a view cannot be read unmasked by pointing the hint at
    // a stream whose fields are not.
    #[tokio::test]
    async fn a_current_version_view_is_masked_as_the_stream_it_is_made_of() {
        let service = service_over_views();

        for statement in [
            "SELECT email FROM rum_views_latest",
            "SELECT email FROM RUM_VIEWS_LATEST v",
            "SELECT * FROM (SELECT email FROM rum_views_latest) t",
        ] {
            let algorithms = service
                .algorithms_for_request(&request(statement, "app"))
                .await
                .unwrap();

            assert!(algorithms.contains_key("email"), "{statement}");
        }

        // The control: without the view there is nothing to mask in `app`.
        let unmasked = service
            .algorithms_for_request(&request("SELECT token FROM app", "app"))
            .await
            .unwrap();

        assert!(!unmasked.contains_key("email"));
    }

    #[tokio::test]
    async fn a_hint_that_names_a_view_is_masked_as_the_stream_behind_it() {
        let service = service_over_views();

        let algorithms = service
            .algorithms_for_request(&request(
                "SELECT email FROM rum_views_latest",
                "rum_views_latest",
            ))
            .await
            .unwrap();

        assert!(algorithms.contains_key("email"));
    }
}
