#![cfg_attr(not(test), deny(clippy::expect_used, clippy::unwrap_used))]

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, AtomicU32};
use std::sync::Arc;

#[macro_use]
extern crate lazy_static;
#[macro_use]
extern crate pest_derive;

pub mod impact_metrics;
mod sendable_closures;
pub mod state;
pub mod strategy_parsing;
pub mod strategy_upgrade;

use ahash::AHashMap;
use arc_swap::{ArcSwap, ArcSwapOption};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use impact_metrics::{
    BucketMetricOptions, CollectedMetric, ImpactMetricRegistry, ImpactMetricsDataSource,
    MetricLabels, MetricOptions,
};
use rand::Rng;
use serde::{de, Deserialize, Serialize};
use state::EnrichedContext;
use std::sync::atomic::Ordering;
use strategy_parsing::{compile_rule, normalized_hash};
use strategy_upgrade::{build_variant_rules, upgrade};
#[cfg(feature = "wasm-types")]
use tsify::Tsify;
pub use unleash_types::client_features::Context;
use unleash_types::client_features::{
    ClientFeature, ClientFeaturesDelta, FeatureDependency, Override, Payload, Segment, Variant,
};
use unleash_types::client_metrics::ToggleStats;

use crate::sendable_closures::RuleFragment;
use crate::state::SdkError;

pub use unleash_types::client_features::ClientFeatures;
pub use unleash_types::client_metrics::MetricBucket;

pub type CompiledState = AHashMap<String, CompiledToggle>;

fn get_toggle<'a>(state: &'a CompiledState, name: &str) -> Option<&'a CompiledToggle> {
    state.get(name)
}

#[cfg(all(feature = "hostname", target_arch = "wasm32"))]
mod wasm_hostname;

pub const SUPPORTED_SPEC_VERSION: &str = "6.1.0";
const VARIANT_NORMALIZATION_SEED: u32 = 86028157;
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
type VariantRuleSet = Vec<(RuleFragment, Vec<CompiledVariant>, String)>;
struct MatchedStrategyVariants<'a> {
    variants: &'a Vec<CompiledVariant>,
    group_id: &'a String,
}

impl MatchedStrategyVariants<'_> {
    fn has_strategy_variants(&self) -> bool {
        !self.variants.is_empty()
    }
}

pub const KNOWN_STRATEGIES: [&str; 8] = [
    "default",
    "userWithId",
    "gradualRolloutUserId",
    "gradualRolloutRandom",
    "applicationHostname",
    "gradualRolloutSessionId",
    "remoteAddress",
    "flexibleRollout",
];

pub struct CompiledToggle {
    pub name: String,
    pub enabled: bool,
    pub feature_type: Option<String>,
    pub compiled_strategy: RuleFragment,
    pub compiled_variant_strategy: Option<Vec<(RuleFragment, Vec<CompiledVariant>, String)>>,
    pub variants: Vec<CompiledVariant>,
    pub impression_data: bool,
    pub project: String,
    pub dependencies: Vec<FeatureDependency>,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "wasm-types", derive(Tsify))]
#[serde(rename_all = "camelCase")]
pub struct ToggleDefinition {
    pub name: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub feature_type: Option<String>,
    pub project: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompiledVariant {
    pub name: String,
    pub weight: i32,
    pub stickiness: Option<String>,
    pub payload: Option<Payload>,
    pub overrides: Option<Vec<Override>>,
}

impl Default for CompiledToggle {
    fn default() -> Self {
        Self {
            name: Default::default(),
            enabled: Default::default(),
            feature_type: None,
            compiled_strategy: Box::new(|_| true),
            compiled_variant_strategy: None,
            variants: Default::default(),
            impression_data: false,
            project: "default".to_string(),
            dependencies: Default::default(),
        }
    }
}

impl From<&Variant> for CompiledVariant {
    fn from(value: &Variant) -> Self {
        CompiledVariant {
            name: value.name.clone(),
            weight: value.weight,
            stickiness: value.stickiness.clone(),
            payload: value.payload.clone(),
            overrides: value.overrides.clone(),
        }
    }
}

fn build_segment_map(segments: &Option<Vec<Segment>>) -> HashMap<i32, Segment> {
    segments
        .as_ref()
        .map(|segments| {
            segments
                .iter()
                .map(|segment| (segment.id, segment.clone()))
                .collect::<HashMap<i32, Segment>>()
        })
        .unwrap_or_default()
}

fn compile_variant_rule(
    toggle: &ClientFeature,
    segment_map: &HashMap<i32, Segment>,
) -> Result<Option<VariantRuleSet>, SdkError> {
    let variant_rules: Option<VariantRuleSet> = build_variant_rules(
        &toggle.strategies.clone().unwrap_or_default(),
        segment_map,
        &toggle.name,
    )?
    .iter()
    .map(|(rule_string, strategy_variants, stickiness, group_id)| {
        let compiled_rule: Option<RuleFragment> = compile_rule(rule_string).ok();
        compiled_rule.map(|rule| {
            (
                rule,
                strategy_variants
                    .iter()
                    .map(|strategy_variant| CompiledVariant {
                        name: strategy_variant.name.clone(),
                        weight: strategy_variant.weight,
                        stickiness: Some(stickiness.clone()),
                        payload: strategy_variant.payload.clone(),
                        overrides: None,
                    })
                    .collect(),
                group_id.clone(),
            )
        })
    })
    .collect();

    Ok(variant_rules)
}

#[derive(Debug, Serialize)]
pub struct EvalWarning {
    pub toggle_name: String,
    pub message: String,
}

pub fn compile_state(
    state: &ClientFeatures,
) -> (AHashMap<String, CompiledToggle>, Vec<EvalWarning>) {
    let mut compiled_state = AHashMap::new();
    let segment_map = build_segment_map(&state.segments);
    let mut warnings = vec![];

    for toggle in &state.features {
        compiled_state.insert(
            toggle.name.clone(),
            compile(toggle, &segment_map, &mut warnings),
        );
    }

    (compiled_state, warnings)
}

pub fn compile(
    toggle: &ClientFeature,
    segment_map: &HashMap<i32, Segment>,
    warnings: &mut Vec<EvalWarning>,
) -> CompiledToggle {
    let enabled_rule = (|| {
        let strategies = toggle.strategies.clone().unwrap_or_default();

        #[cfg(not(feature = "advanced-rules"))]
        let rule_text = upgrade(&strategies, segment_map)?;

        #[cfg(feature = "advanced-rules")]
        let rule_text: String = {
            if let Some(enabled_rule) = &toggle.enabled_rule {
                enabled_rule.clone()
            } else {
                upgrade(&strategies, segment_map)?
            }
        };

        compile_rule(rule_text.as_str())
    })()
    .unwrap_or_else(|e| {
        warnings.push(EvalWarning {
            toggle_name: toggle.name.clone(),
            message: format!("Failed to compile toggle, this will always be off {e:?}"),
        });

        Box::new(|_| false)
    });

    let get_variant_rule = compile_variant_rule(toggle, segment_map).unwrap_or_else(|e| {
        warnings.push(EvalWarning {
            toggle_name: toggle.name.clone(),
            message: format!(
                "Failed to compile toggle, this will always resolve to the default variant {e:?}"
            ),
        });

        None
    });

    CompiledToggle {
        name: toggle.name.clone(),
        enabled: toggle.enabled,
        feature_type: toggle.feature_type.clone(),
        compiled_variant_strategy: get_variant_rule,
        variants: compile_variants(&toggle.variants),
        compiled_strategy: enabled_rule,
        impression_data: toggle.impression_data.unwrap_or_default(),
        project: toggle.project.clone().unwrap_or("default".to_string()),
        dependencies: toggle.dependencies.clone().unwrap_or_default(),
    }
}

fn compile_variants(variants: &Option<Vec<Variant>>) -> Vec<CompiledVariant> {
    if let Some(variants) = variants {
        variants.iter().map(CompiledVariant::from).collect()
    } else {
        vec![]
    }
}

#[derive(Debug)]
pub struct IPAddress(pub IpAddr);

impl<'de> de::Deserialize<'de> for IPAddress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            let s = String::deserialize(deserializer)?;
            s.parse::<IpAddr>()
                .map_err(de::Error::custom)
                .map(IPAddress)
        } else {
            unimplemented!();
        }
    }
}

struct Metric {
    yes: AtomicU32,
    no: AtomicU32,
    variants: DashMap<String, AtomicU32>,
}

pub struct EngineState {
    compiled_state: ArcSwapOption<CompiledState>,
    previous_state: ArcSwap<ClientFeatures>,
    toggle_metrics: DashMap<String, Metric>,
    toggle_metrics_start: AtomicI64,
    pub started: DateTime<Utc>,
    impact_metrics: impact_metrics::InMemoryMetricRegistry,
    #[cfg(feature = "advanced-rules")]
    pub segment_rules: ArcSwap<HashMap<String, RuleFragment>>,
}

impl EngineState {
    pub fn initial_state(started: DateTime<Utc>) -> Self {
        Self {
            compiled_state: Default::default(),
            toggle_metrics: Default::default(),
            toggle_metrics_start: AtomicI64::new(started.timestamp_millis()),
            previous_state: Default::default(),
            started,
            impact_metrics: Default::default(),
            #[cfg(feature = "advanced-rules")]
            segment_rules: Default::default(),
        }
    }
}

#[cfg(feature = "wall-clock")]
impl Default for EngineState {
    fn default() -> Self {
        Self {
            compiled_state: Default::default(),
            toggle_metrics: Default::default(),
            toggle_metrics_start: AtomicI64::new(Utc::now().timestamp_millis()),
            previous_state: Default::default(),
            started: Utc::now(),
            impact_metrics: Default::default(),
            #[cfg(feature = "advanced-rules")]
            segment_rules: Default::default(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum UpdateMessage {
    FullResponse(ClientFeatures),
    PartialUpdate(ClientFeaturesDelta),
}

#[derive(Clone, Debug)]
pub struct ResolvedToggle {
    pub enabled: bool,
    pub impression_data: bool,
    pub project: String,
    pub variant: ExtendedVariantDef,
}

impl EngineState {
    pub fn apply_delta(&self, delta: &ClientFeaturesDelta) -> Option<Vec<EvalWarning>> {
        let mut new_state: ClientFeatures = self.previous_state.load().as_ref().clone();
        new_state.apply_delta(delta);
        self.apply_client_features(new_state)
    }

    pub fn count_toggle(&self, name: &str, enabled: bool) {
        self.toggle_metrics
            .entry(name.to_owned())
            .and_modify(|metric| {
                if enabled {
                    metric.yes.fetch_add(1, Ordering::Relaxed);
                } else {
                    metric.no.fetch_add(1, Ordering::Relaxed);
                }
            })
            .or_insert_with(|| {
                let yes = AtomicU32::new(0);
                let no = AtomicU32::new(0);

                if enabled {
                    yes.fetch_add(1, Ordering::Relaxed);
                } else {
                    no.fetch_add(1, Ordering::Relaxed);
                }

                Metric {
                    yes,
                    no,
                    variants: DashMap::default(),
                }
            });
    }

    pub fn count_variant(&self, toggle_name: &str, variant: &str) {
        self.toggle_metrics
            .entry(toggle_name.to_owned())
            .and_modify(|metric| {
                metric
                    .variants
                    .entry(variant.to_string())
                    .and_modify(|v| {
                        v.fetch_add(1, Ordering::Relaxed);
                    })
                    .or_insert(AtomicU32::new(1));
            })
            .or_insert_with(|| {
                let variants = DashMap::default();
                variants.insert(variant.to_string(), AtomicU32::new(1));
                Metric {
                    yes: AtomicU32::new(0),
                    no: AtomicU32::new(0),
                    variants,
                }
            });
    }

    pub fn define_counter(&self, opts: MetricOptions) {
        self.impact_metrics.define_counter(opts);
    }

    pub fn inc_counter(&self, name: &str) {
        self.impact_metrics.inc_counter(name);
    }

    pub fn inc_counter_by(&self, name: &str, value: i64) {
        self.impact_metrics.inc_counter_by(name, value);
    }

    pub fn inc_counter_with_labels(&self, name: &str, value: i64, labels: &MetricLabels) {
        self.impact_metrics
            .inc_counter_with_labels(name, value, labels);
    }

    pub fn define_gauge(&self, opts: MetricOptions) {
        self.impact_metrics.define_gauge(opts);
    }

    pub fn set_gauge(&self, name: &str, value: f64) {
        self.impact_metrics.set_gauge(name, value);
    }

    pub fn set_gauge_with_labels(&self, name: &str, value: f64, labels: &MetricLabels) {
        self.impact_metrics
            .set_gauge_with_labels(name, value, labels);
    }

    pub fn inc_gauge(&self, name: &str) {
        self.impact_metrics.inc_gauge(name);
    }

    pub fn inc_gauge_by(&self, name: &str, value: f64) {
        self.impact_metrics.inc_gauge_by(name, value);
    }

    pub fn inc_gauge_with_labels(&self, name: &str, value: f64, labels: &MetricLabels) {
        self.impact_metrics
            .inc_gauge_with_labels(name, value, labels);
    }

    pub fn dec_gauge(&self, name: &str) {
        self.impact_metrics.dec_gauge(name);
    }

    pub fn dec_gauge_by(&self, name: &str, value: f64) {
        self.impact_metrics.dec_gauge_by(name, value);
    }

    pub fn dec_gauge_with_labels(&self, name: &str, value: f64, labels: &MetricLabels) {
        self.impact_metrics
            .dec_gauge_with_labels(name, value, labels);
    }

    pub fn define_histogram(&self, opts: BucketMetricOptions) {
        self.impact_metrics.define_histogram(opts);
    }

    pub fn observe_histogram(&self, name: &str, value: f64) {
        self.impact_metrics.observe_histogram(name, value);
    }

    pub fn observe_histogram_with_labels(&self, name: &str, value: f64, labels: &MetricLabels) {
        self.impact_metrics
            .observe_histogram_with_labels(name, value, labels);
    }

    pub fn collect_impact_metrics(&self) -> Vec<CollectedMetric> {
        self.impact_metrics.collect()
    }

    pub fn restore_impact_metrics(&self, metrics: Vec<CollectedMetric>) {
        self.impact_metrics.restore(metrics);
    }

    pub fn get_metrics(&self, close_time: DateTime<Utc>) -> Option<MetricBucket> {
        let metrics: HashMap<String, ToggleStats> = self
            .toggle_metrics
            .iter()
            .filter_map(|metric_pair| {
                let toggle_name = metric_pair.key();
                let metric_info = metric_pair.value();

                let yes = metric_info.yes.swap(0, Ordering::Relaxed);
                let no = metric_info.no.swap(0, Ordering::Relaxed);

                let variants: HashMap<String, u32> = metric_info
                    .variants
                    .iter()
                    .filter_map(|pair| {
                        let variant_metric = pair.value();
                        let variant_name = pair.key();

                        let variant_count = variant_metric.swap(0, Ordering::Relaxed);
                        if variant_count > 0 {
                            Some((variant_name.clone(), variant_count))
                        } else {
                            None
                        }
                    })
                    .collect();

                if yes > 0 || no > 0 || !variants.is_empty() {
                    Some((toggle_name.clone(), ToggleStats { yes, no, variants }))
                } else {
                    None
                }
            })
            .collect();

        if !metrics.is_empty() {
            let start_ms = self
                .toggle_metrics_start
                .swap(close_time.timestamp_millis(), Ordering::Relaxed);

            // reasonably sure this is infallible but expect/unwrap are denied
            // in this crate so we're silent failing here. "Now" is a reasonable
            // assumption here that should result in harmless behavior
            let start = DateTime::<Utc>::from_timestamp_millis(start_ms).unwrap_or_else(Utc::now);

            Some(MetricBucket {
                toggles: metrics,
                start,
                stop: close_time,
            })
        } else {
            None
        }
    }

    pub fn restore_metrics(&self, metrics: MetricBucket) {
        for (toggle_name, toggle_stats) in metrics.toggles {
            if let Some(toggle_metric) = self.toggle_metrics.get(&toggle_name) {
                toggle_metric
                    .yes
                    .fetch_add(toggle_stats.yes, Ordering::Relaxed);
                toggle_metric
                    .no
                    .fetch_add(toggle_stats.no, Ordering::Relaxed);

                for (variant_name, variant_count) in toggle_stats.variants {
                    if let Some(variant_metric) = toggle_metric.variants.get(&variant_name) {
                        variant_metric.fetch_add(variant_count, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    fn is_parent_dependency_satisfied(
        &self,
        toggle: &CompiledToggle,
        enriched_context: &EnrichedContext,
    ) -> bool {
        let snapshot = self.compiled_state.load();
        let Some(state) = snapshot.as_ref() else {
            return false;
        };

        toggle.dependencies.iter().all(|parent_dependency| {
            let context = enriched_context.with_toggle_name(toggle.name.as_str());
            let Some(compiled_parent) = get_toggle(state, &parent_dependency.feature) else {
                return false;
            };

            if !compiled_parent.dependencies.is_empty() {
                return false;
            }

            let parent_enabled = self.enabled(compiled_parent, &context);
            let expected_parent_enabled_state = parent_dependency.enabled.unwrap_or(true);
            let parent_variant = self.check_variant_by_toggle(compiled_parent, &context);

            let is_variant_dependency_satisfied = {
                if let (Some(expected_variants), Some(actual_variant)) =
                    (&parent_dependency.variants, parent_variant)
                {
                    expected_variants.is_empty() || expected_variants.contains(&actual_variant.name)
                } else {
                    true
                }
            };

            if !is_variant_dependency_satisfied {
                return false;
            }

            parent_enabled == expected_parent_enabled_state
        })
    }

    fn enabled(&self, toggle: &CompiledToggle, context: &EnrichedContext) -> bool {
        #[cfg(feature = "advanced-rules")]
        let segment_rules = context
            .segment_rules
            .is_none()
            .then(|| self.segment_rules.load());
        #[cfg(feature = "advanced-rules")]
        let context = &context.with_segment_rules(segment_rules.as_deref().map(Arc::as_ref));

        toggle.enabled
            && self.is_parent_dependency_satisfied(toggle, context)
            && (toggle.compiled_strategy)(context)
    }

    pub fn resolve_all(
        &self,
        context: &Context,
        external_values: &Option<HashMap<String, bool>>,
    ) -> Option<HashMap<String, ResolvedToggle>> {
        self.compiled_state.load().as_ref().map(|state| {
            state
                .iter()
                .map(|(name, toggle)| {
                    let enriched_context =
                        EnrichedContext::from(context, name, external_values.as_ref());

                    let enabled = self.enabled(toggle, &enriched_context);
                    (
                        name.clone(),
                        ResolvedToggle {
                            enabled,
                            impression_data: toggle.impression_data,
                            variant: self.get_variant(name, context, external_values),
                            project: toggle.project.clone(),
                        },
                    )
                })
                .collect()
        })
    }

    pub fn resolve(
        &self,
        name: &str,
        context: &Context,
        external_values: &Option<HashMap<String, bool>>,
    ) -> Option<ResolvedToggle> {
        self.compiled_state.load().as_ref().and_then(|state| {
            state.get(name).map(|compiled_toggle| ResolvedToggle {
                enabled: self.enabled(
                    compiled_toggle,
                    &EnrichedContext::from(context, name, external_values.as_ref()),
                ),
                impression_data: compiled_toggle.impression_data,
                variant: self.get_variant(name, context, external_values),
                project: compiled_toggle.project.clone(),
            })
        })
    }

    pub fn list_known_toggles(&self) -> Vec<ToggleDefinition> {
        self.compiled_state
            .load()
            .as_ref()
            .map(|state| {
                state
                    .iter()
                    .map(|pair| {
                        let toggle = pair.1;
                        ToggleDefinition {
                            feature_type: toggle.feature_type.clone(),
                            name: toggle.name.clone(),
                            project: toggle.project.clone(),
                            enabled: toggle.enabled,
                        }
                    })
                    .collect::<Vec<ToggleDefinition>>()
            })
            .unwrap_or_default()
    }

    pub fn should_emit_impression_event(&self, name: &str) -> bool {
        self.compiled_state
            .load()
            .as_ref()
            .and_then(|state| {
                state
                    .get(name)
                    .map(|compiled_toggle| compiled_toggle.impression_data)
            })
            .unwrap_or_default()
    }

    pub fn check_enabled(&self, context: &EnrichedContext) -> Option<bool> {
        let snapshot = self.compiled_state.load();
        let state = snapshot.as_ref()?;
        let toggle = get_toggle(state, context.toggle_name)?;
        Some(self.enabled(toggle, context))
    }

    pub fn is_enabled(
        &self,
        name: &str,
        context: &Context,
        external_values: &Option<HashMap<String, bool>>,
    ) -> bool {
        let snapshot = self.compiled_state.load();
        let Some(state) = snapshot.as_ref() else {
            return false;
        };

        let enriched_context = EnrichedContext::from(context, name, external_values.as_ref());

        get_toggle(state, name)
            .map(|toggle| self.enabled(toggle, &enriched_context))
            .unwrap_or_default()
    }

    fn resolve_variant<'a>(
        &self,
        variants: &'a [CompiledVariant],
        group_id: &str,
        context: &EnrichedContext,
    ) -> Option<&'a CompiledVariant> {
        if variants.is_empty() {
            return None;
        }
        if let Some(found_override) = check_for_variant_override(variants, context) {
            return Some(found_override);
        }
        let total_weight: u32 = variants.iter().map(|var| var.weight as u32).sum();

        let stickiness = variants.first().and_then(|v| v.stickiness.as_deref());

        let target = match get_seed(stickiness, context) {
            Some(seed) => {
                normalized_hash(group_id, seed, total_weight, VARIANT_NORMALIZATION_SEED).ok()?
            }
            None => rand::rng().random_range(1..=total_weight),
        };

        let mut total_weight = 0;
        for variant in variants {
            total_weight += variant.weight as u32;
            if total_weight >= target {
                return Some(variant);
            }
        }
        None
    }

    fn compute_variant_strategies<'a>(
        &self,
        toggle: &'a CompiledToggle,
        context: &EnrichedContext,
    ) -> Option<MatchedStrategyVariants<'a>> {
        toggle
            .compiled_variant_strategy
            .as_ref()
            .and_then(|variant_strategies| {
                variant_strategies
                    .iter()
                    .find_map(|(rule, rule_variants, group_id)| {
                        (rule)(context).then_some(MatchedStrategyVariants {
                            variants: rule_variants,
                            group_id,
                        })
                    })
            })
    }

    fn choose_variant(
        &self,
        toggle: &CompiledToggle,
        context: &EnrichedContext,
        matched_strategy: Option<MatchedStrategyVariants<'_>>,
    ) -> Option<VariantDef> {
        let variant = match matched_strategy {
            Some(strategy) if strategy.has_strategy_variants() => {
                self.resolve_variant(strategy.variants, strategy.group_id, context)
            }
            // Unleash can and will send empty lists for strategy variants when they aren't set
            // in that case, we should treat it the same as missing variants and
            // attempt to fall back to the top level variant
            Some(_) | None => self.resolve_variant(&toggle.variants, &toggle.name, context),
        };

        variant.map(|variant| VariantDef {
            name: variant.name.clone(),
            payload: variant.payload.clone(),
            enabled: true,
        })
    }

    fn check_variant_by_toggle(
        &self,
        toggle: &CompiledToggle,
        context: &EnrichedContext,
    ) -> Option<VariantDef> {
        let strategy_variants = self.compute_variant_strategies(toggle, context);
        self.choose_variant(toggle, context, strategy_variants)
    }

    fn variant_enabled<'a>(
        &self,
        toggle: &'a CompiledToggle,
        context: &EnrichedContext,
    ) -> (bool, Option<MatchedStrategyVariants<'a>>) {
        #[cfg(feature = "advanced-rules")]
        let segment_rules = context
            .segment_rules
            .is_none()
            .then(|| self.segment_rules.load());
        #[cfg(feature = "advanced-rules")]
        let context = &context.with_segment_rules(segment_rules.as_deref().map(Arc::as_ref));

        if !toggle.enabled || !self.is_parent_dependency_satisfied(toggle, context) {
            return (false, None);
        }

        let strategy_variants = self.compute_variant_strategies(toggle, context);
        if strategy_variants.is_some() {
            return (true, strategy_variants);
        }

        if toggle
            .compiled_variant_strategy
            .as_ref()
            .is_some_and(|strategies| !strategies.is_empty())
        {
            return (false, None);
        }

        ((toggle.compiled_strategy)(context), None)
    }

    pub fn check_variant(&self, context: &EnrichedContext) -> Option<VariantDef> {
        let snapshot = self.compiled_state.load();
        let state = snapshot.as_ref()?;

        get_toggle(state, context.toggle_name).map(|toggle| {
            let (enabled, strategy_variants) = self.variant_enabled(toggle, context);
            if enabled {
                self.choose_variant(toggle, context, strategy_variants)
                    .unwrap_or_default()
            } else {
                VariantDef::default()
            }
        })
    }

    pub fn get_variant(
        &self,
        name: &str,
        context: &Context,
        external_values: &Option<HashMap<String, bool>>,
    ) -> ExtendedVariantDef {
        let snapshot = self.compiled_state.load();
        let Some(state) = snapshot.as_ref() else {
            return VariantDef::default().to_enriched_response(false);
        };

        let toggle = get_toggle(state, name);

        let enriched_context = EnrichedContext::from(context, name, external_values.as_ref());

        let (enabled, strategy_variants) = toggle
            .map(|toggle| self.variant_enabled(toggle, &enriched_context))
            .unwrap_or((false, None));

        let variant = match toggle {
            Some(toggle) if enabled => {
                self.choose_variant(toggle, &enriched_context, strategy_variants)
            }
            _ => None,
        }
        .unwrap_or_default();

        variant.to_enriched_response(enabled)
    }

    pub fn take_state(&self, message: UpdateMessage) -> Option<Vec<EvalWarning>> {
        match message {
            UpdateMessage::PartialUpdate(delta) => self.apply_delta(&delta),
            UpdateMessage::FullResponse(state) => self.apply_client_features(state),
        }
    }

    pub fn get_state(&self) -> ClientFeatures {
        let snapshot = self.compiled_state.load();
        if snapshot.is_some() {
            self.previous_state.load().as_ref().clone()
        } else {
            ClientFeatures::default()
        }
    }

    pub fn apply_client_features(&self, toggles: ClientFeatures) -> Option<Vec<EvalWarning>> {
        let (compiled_state, warnings) = compile_state(&toggles);
        self.previous_state.store(Arc::new(toggles));
        self.compiled_state.store(Some(Arc::new(compiled_state)));
        if !warnings.is_empty() {
            Some(warnings)
        } else {
            None
        }
    }
}

fn get_seed<'a>(stickiness: Option<&str>, context: &'a EnrichedContext<'a>) -> Option<&'a str> {
    match stickiness {
        Some("default") | None => context.user_id.or(context.session_id),
        Some(custom) => match custom {
            "userId" => context.user_id,
            "sessionId" => context.session_id,
            "environment" => context.environment,
            "appName" => context.app_name,
            "remoteAddress" => context.remote_address,
            _ => context
                .properties
                .as_ref()
                .and_then(|props| props.get(custom)),
        },
    }
}

fn lookup_override_context<'a>(
    variant_override: &Override,
    context: &'a EnrichedContext<'a>,
) -> Option<&'a str> {
    match variant_override.context_name.as_str() {
        "userId" => context.user_id,
        "sessionId" => context.session_id,
        "environment" => context.environment,
        "appName" => context.app_name,
        "currentTime" => context.current_time,
        "remoteAddress" => context.remote_address,
        _ => context
            .properties
            .as_ref()
            .and_then(|props| props.get(variant_override.context_name.as_str())),
    }
}

fn check_for_variant_override<'a>(
    variants: &'a [CompiledVariant],
    context: &EnrichedContext<'_>,
) -> Option<&'a CompiledVariant> {
    for variant in variants {
        if let Some(overrides) = &variant.overrides {
            for o in overrides {
                if let Some(context_property) = lookup_override_context(o, context) {
                    if o.values.iter().any(|v| v.as_str() == context_property) {
                        return Some(variant);
                    }
                }
            }
        }
    }
    None
}

#[derive(Deserialize, Serialize, Debug, PartialEq, Eq, Clone)]
pub struct VariantDef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Payload>,
    pub enabled: bool,
}

impl VariantDef {
    pub fn to_enriched_response(&self, toggle_enabled: bool) -> ExtendedVariantDef {
        ExtendedVariantDef {
            name: self.name.clone(),
            payload: self.payload.clone(),
            enabled: self.enabled,
            feature_enabled: toggle_enabled,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, PartialEq, Eq, Clone)]
#[cfg_attr(feature = "wasm-types", derive(Tsify))]
#[serde(rename_all = "camelCase")]
pub struct ExtendedVariantDef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Payload>,
    pub enabled: bool,
    pub feature_enabled: bool,
}

impl Default for VariantDef {
    fn default() -> Self {
        Self {
            name: "disabled".into(),
            payload: None,
            enabled: false,
        }
    }
}

#[cfg(test)]
mod test {
    use ahash::AHashMap;
    use arc_swap::ArcSwapOption;
    use chrono::Utc;
    use serde::Deserialize;
    use std::{
        collections::HashMap,
        fs,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use test_case::test_case;
    use unleash_types::client_features::{
        ClientFeaturesDelta, FeatureDependency, Override, Payload,
    };

    use crate::{
        check_for_variant_override, get_seed, get_toggle, state::EnrichedContext, CompiledToggle,
        CompiledVariant, Context, EngineState, UpdateMessage, VariantDef,
    };

    const SPEC_FOLDER: &str = "../client-specification/specifications";

    #[derive(Deserialize, Debug)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct TestSuite {
        pub(crate) state: UpdateMessage,
        pub(crate) tests: Option<Vec<TestCase>>,
        pub(crate) variant_tests: Option<Vec<VariantTestCase>>,
    }

    #[derive(Deserialize, Debug)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct TestCase {
        pub(crate) description: String,
        pub(crate) context: Context,
        pub(crate) toggle_name: String,
        pub(crate) expected_result: bool,
    }

    #[derive(Deserialize, Debug)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct VariantTestCase {
        pub(crate) description: String,
        pub(crate) context: Context,
        pub(crate) toggle_name: String,
        pub(crate) expected_result: TestCaseVariantDef,
    }

    #[derive(Deserialize, Debug)]
    pub struct TestCaseVariantDef {
        pub name: String,
        pub payload: Option<Payload>,
        pub enabled: bool,
        pub feature_enabled: bool,
    }

    fn load_spec(spec_name: &str) -> TestSuite {
        let spec_path = format!("{SPEC_FOLDER}/{spec_name}");
        let spec_data =
            fs::read_to_string(spec_path).expect("Should have been able to read the file");
        serde_json::from_str(&spec_data).expect("Failed to parse client spec")
    }

    fn load_delta(delta_name: &str) -> ClientFeaturesDelta {
        let delta_path = format!("../test-data/{delta_name}");
        let delta = fs::read_to_string(delta_path).expect("Should have been able to read the file");
        serde_json::from_str(&delta).expect("Failed to parse client spec")
    }

    #[test]
    fn can_load_single() {
        let delta = load_delta("delta_base.json");
        let engine = EngineState::default();
        engine.apply_delta(&delta);
        let snapshot = engine.compiled_state.load();
        let state = snapshot.as_ref().unwrap();

        assert!(get_toggle(&state, "test-flag").is_some())
    }

    #[test]
    fn can_update_existing_state() {
        let delta = load_delta("delta_base.json");
        let patch = load_delta("delta_patch.json");
        let engine = EngineState::default();
        let context = Context {
            user_id: Some("4".into()),
            ..Context::default()
        };

        engine.apply_delta(&delta);
        let snapshot = engine.compiled_state.load();
        let state = snapshot.as_ref().unwrap();

        assert!(!engine.is_enabled("test-flag", &context, &None));
        assert!(get_toggle(&state, "removed-flag").is_some());
        assert!(!engine.is_enabled("segment-flag", &context, &None));
        engine.apply_delta(&patch);

        let snapshot = engine.compiled_state.load();
        let state = snapshot.as_ref().unwrap();
        assert!(engine.is_enabled("test-flag", &context, &None));
        assert!(get_toggle(&state, "removed-flag").is_none());
        assert!(engine.is_enabled("segment-flag", &context, &None));
    }

    #[test_case("01-simple-examples.json"; "Basic client spec")]
    #[test_case("02-user-with-id-strategy.json"; "User Id with strategy")]
    #[test_case("03-gradual-rollout-user-id-strategy.json"; "Gradual Rollout user id strategy")]
    #[test_case("04-gradual-rollout-session-id-strategy.json"; "Gradual Rollout session-id strategy")]
    #[test_case("05-gradual-rollout-random-strategy.json"; "Gradual Rollout random")]
    #[test_case("06-remote-address-strategy.json"; "Remote address")]
    #[test_case("07-multiple-strategies.json"; "Multiple strategies")]
    #[test_case("08-variants.json"; "Variants")]
    #[test_case("09-strategy-constraints.json"; "Strategy constraints")]
    #[test_case("10-flexible-rollout-strategy.json"; "Flexible rollout strategy")]
    #[test_case("11-strategy-constraints-edge-cases.json"; "Strategy constraint edge cases")]
    #[test_case("12-custom-stickiness.json"; "Custom stickiness")]
    #[test_case("13-constraint-operators.json"; "Advanced constraints")]
    #[test_case("14-constraint-semver-operators.json"; "Semver constraints")]
    #[test_case("15-global-constraints.json"; "Segments")]
    #[test_case("16-strategy-variants.json"; "Strategy variants")]
    #[test_case("17-dependent-features.json"; "Dependent features")]
    #[test_case("18-utf8-flag-names.json"; "UTF-8 tests")]
    #[test_case("19-delta-api-hydration.json"; "Delta hydration tests")]
    #[test_case("20-delta-api-events.json"; "Delta events tests")]
    #[test_case("21-regex-constraint-operators.json"; "Regex constraint operators")]
    #[test_case("22-cidr-constraint-operators.json"; "Cidr constraints")]

    fn run_client_spec(spec_name: &str) {
        let spec = load_spec(spec_name);
        let engine = EngineState::default();
        engine.take_state(spec.state);

        if let Some(mut tests) = spec.tests {
            while let Some(test_case) = tests.pop() {
                println!(
                    "Executing test {:?} with toggle name{:?} against context{:?}",
                    &test_case.description, &test_case.toggle_name, &test_case.context
                );
                let expected = test_case.expected_result;
                let actual = engine.is_enabled(&test_case.toggle_name, &test_case.context, &None);
                if expected != actual {
                    panic!(
                        "Test case: '{}' does not match. Expected: {}, actual: {}",
                        test_case.description, expected, actual
                    );
                }
            }
        };
        if let Some(mut variant_tests) = spec.variant_tests {
            while let Some(test_case) = variant_tests.pop() {
                println!(
                    "Executing test {:?} with toggle name{:?} against context{:?}",
                    &test_case.description, &test_case.toggle_name, &test_case.context
                );
                let expected = test_case.expected_result;
                let actual = engine.get_variant(&test_case.toggle_name, &test_case.context, &None);
                assert_eq!(expected.enabled, actual.enabled);
                assert_eq!(expected.feature_enabled, actual.feature_enabled);
                assert_eq!(expected.name, actual.name);
                assert_eq!(expected.payload, actual.payload);
            }
        }
    }

    #[test]
    pub fn stickiness_for_variants_falls_back_to_random_if_no_context_property_present() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "cool-animals".to_string(),
            CompiledToggle {
                name: "cool-animals".into(),
                enabled: true,
                variants: vec![CompiledVariant {
                    name: "iguana".into(),
                    weight: 100,
                    stickiness: Some("userId".into()),
                    payload: None,
                    overrides: None,
                }],
                ..CompiledToggle::default()
            },
        );
        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };
        let context = Context::default();

        state.get_variant("cool-animals", &context, &None);
    }

    #[test]
    pub fn get_variant_resolves_to_default_variant_when_variants_is_empty() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "test".to_string(),
            CompiledToggle {
                name: "test".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![],
                ..CompiledToggle::default()
            },
        );
        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };
        let context = Context::default();

        assert_eq!(
            state.get_variant("test", &context, &None),
            VariantDef::default().to_enriched_response(true)
        );
    }

    #[test]
    pub fn no_valid_metrics_yields_none() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        let metrics = state.get_metrics(Utc::now());
        assert!(metrics.is_none());
    }

    #[test]
    pub fn getting_metrics_clears_existing_metrics() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        state.count_toggle("some-toggle", true);

        let metrics = state.get_metrics(Utc::now());
        assert!(metrics.is_some());

        let metrics = state.get_metrics(Utc::now());
        assert!(metrics.is_none());
    }

    #[test]
    fn restore_metrics_adds_collected_counts_to_new_metrics() {
        let state = EngineState::default();
        state.count_toggle("some-toggle", true);
        state.count_toggle("some-toggle", false);
        state.count_variant("some-toggle", "some-variant");

        let collected = state.get_metrics(Utc::now()).unwrap();
        assert!(state.get_metrics(Utc::now()).is_none());

        state.count_toggle("some-toggle", true);
        state.count_variant("some-toggle", "some-variant");
        state.count_variant("some-toggle", "new-variant");
        state.restore_metrics(collected);

        let restored = state.get_metrics(Utc::now()).unwrap();
        let stats = &restored.toggles["some-toggle"];
        assert_eq!(stats.yes, 2);
        assert_eq!(stats.no, 1);
        assert_eq!(stats.variants["some-variant"], 2);
        assert_eq!(stats.variants["new-variant"], 1);
        assert!(state.get_metrics(Utc::now()).is_none());
    }

    #[test]
    pub fn getting_metrics_restarts_time() {
        let initial_start = Utc::now();
        let compiled_state = AHashMap::new();
        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..EngineState::initial_state(initial_start)
        };

        state.count_toggle("some-test-toggle", true);

        let first_close = initial_start + chrono::Duration::milliseconds(1);
        let second_close = first_close + chrono::Duration::milliseconds(1);
        let metrics = state.get_metrics(first_close).unwrap();
        let start = metrics.start;

        state.count_toggle("some-test-toggle", true);
        let metrics = state.get_metrics(second_close).unwrap();
        let new_start = metrics.start;

        assert!(new_start > start);
    }

    #[test]
    fn get_variant_and_is_enabled_do_not_increment_metrics() {
        let toggle_name = "a-toggle";
        let variant_name = "a-variant";
        let context = Context::default();

        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            toggle_name.to_string(),
            CompiledToggle {
                name: toggle_name.into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![CompiledVariant {
                    name: variant_name.into(),
                    weight: 1,
                    stickiness: None,
                    payload: None,
                    overrides: None,
                }],
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        // quick sanity check that we do get metrics back when we expect
        state.count_variant(toggle_name, variant_name);
        let metrics = state.get_metrics(Utc::now());
        assert!(metrics.is_some());

        // but these definitely should not yield metrics
        state.get_variant(toggle_name, &context, &None);
        let metrics = state.get_metrics(Utc::now());
        assert!(metrics.is_none());

        state.is_enabled(toggle_name, &context, &None);
        let metrics = state.get_metrics(Utc::now());
        assert!(metrics.is_none());
    }

    #[test_case(Some("default"), Some("sessionId"), Some("userId"), Some("userId"); "should return userId for default stickiness")]
    #[test_case(None, Some("sessionId"), Some("userId"), Some("userId"); "should use default stickiness if none is defined")]
    #[test_case(Some("userId"), Some("sessionId"), None, None; "should use custom userId stickiness")]
    #[test_case(Some("sessionId"), Some("sessionId"), Some("userId"), Some("sessionId"); "should use custom sessionId stickiness")]
    #[test_case(Some("random"), Some("sessionId"), Some("userId"), None; "should return no seed for random stickiness")]
    #[test_case(Some("customId"), Some("sessionId"), Some("userId"), Some("customId"); "should use custom stickiness")]
    pub fn test_get_seed(
        stickiness: Option<&str>,
        session_id: Option<&str>,
        user_id: Option<&str>,
        expected: Option<&str>,
    ) {
        let mut context = Context {
            session_id: session_id.map(String::from),
            user_id: user_id.map(String::from),
            ..Default::default()
        };

        context
            .properties
            .as_mut()
            .unwrap()
            .insert("customId".to_string(), "customId".to_string());

        let enriched_context = EnrichedContext::from(&context, "some-toggle", None);

        assert_eq!(get_seed(stickiness, &enriched_context), expected);
    }

    #[test]
    fn resolves_all_toggles() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![CompiledVariant {
                    name: "test-variant".into(),
                    weight: 100,
                    stickiness: None,
                    payload: None,
                    overrides: None,
                }],
                ..CompiledToggle::default()
            },
        );

        compiled_state.insert(
            "some-toggle-other".to_string(),
            CompiledToggle {
                name: "some-toggle-other".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        let blank_context = Context::default();
        let toggles = state.resolve_all(&blank_context, &None).unwrap();
        let resolved_variant = toggles.get("some-toggle").unwrap().variant.name.clone();
        let unresolved_variant = toggles
            .get("some-toggle-other")
            .unwrap()
            .variant
            .name
            .clone();

        assert_eq!(resolved_variant, "test-variant".to_string());
        assert_eq!(unresolved_variant, "disabled".to_string());
        assert_eq!(toggles.len(), 2);
    }

    #[test]
    fn resolves_single_toggles() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![CompiledVariant {
                    name: "test-variant".into(),
                    weight: 100,
                    stickiness: None,
                    payload: None,
                    overrides: None,
                }],
                ..CompiledToggle::default()
            },
        );

        compiled_state.insert(
            "some-toggle-other".to_string(),
            CompiledToggle {
                name: "some-toggle-other".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        let blank_context = Context::default();
        let toggle = state.resolve("some-toggle", &blank_context, &None).unwrap();
        let resolved_variant = toggle.variant.name;

        assert!(toggle.enabled);
        assert_eq!(resolved_variant, "test-variant".to_string());
    }

    // The client spec doesn't actually enforce anything except userId for variant overrides, so this is
    // getting its own test set until the client spec can take over that responsibility
    #[test_case("userId", "7", &["7"], true; "Basic example")]
    #[test_case("userId", "7", &["7", "8"], true; "With multiple values")]
    #[test_case("userId", "7", &["2", "9"], false; "Expected not to match against missing property")]
    #[test_case("sessionId", "7", &["2", "7"], true; "Resolves against session id")]
    #[test_case("remoteAddress", "7", &["2", "7"], true; "Resolves against remote address")]
    #[test_case("environment", "7", &["2", "7"], true; "Resolves against environment")]
    #[test_case("currentTime", "7", &["2", "7"], true; "Resolves against currentTime")]
    #[test_case("appName", "7", &["2", "7"], true; "Resolves against app name")]
    #[test_case("someArbContext", "7", &["2", "7"], true; "Resolves against arbitrary context field")]
    fn variant_override_resolves_with_arbitrary_context_fields(
        context_name: &str,
        context_values: &str,
        override_values: &[&str],
        expected: bool,
    ) {
        let context = to_context(context_name, context_values);

        let variants = vec![CompiledVariant {
            name: "test".into(),
            weight: 1000,
            stickiness: None,
            payload: None,
            overrides: Some(vec![Override {
                context_name: context_name.into(),
                values: override_values.iter().map(|s| s.to_string()).collect(),
            }]),
        }];
        let enriched_context = EnrichedContext::from(&context, "some-toggle", None);

        let result = check_for_variant_override(&variants, &enriched_context);
        assert_eq!(result.is_some(), expected);
    }

    fn to_context(name: &str, value: &str) -> Context {
        match name {
            "userId" => Context {
                user_id: Some(value.into()),
                ..Context::default()
            },
            "sessionId" => Context {
                session_id: Some(value.into()),
                ..Context::default()
            },
            "environment" => Context {
                environment: Some(value.into()),
                ..Context::default()
            },
            "appName" => Context {
                app_name: Some(value.into()),
                ..Context::default()
            },
            "currentTime" => Context {
                current_time: Some(value.into()),
                ..Context::default()
            },
            "remoteAddress" => Context {
                remote_address: Some(value.into()),
                ..Context::default()
            },
            _ => {
                let mut context = Context::default();
                let mut props = HashMap::new();
                props.insert(name.into(), value.into());
                context.properties = Some(props);
                context
            }
        }
    }

    #[test]
    pub fn strategy_variants_are_selected_over_base_variants_if_present() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![CompiledVariant {
                    name: "should-be-ignored".into(),
                    weight: 100,
                    stickiness: None,
                    payload: None,
                    overrides: None,
                }],
                compiled_variant_strategy: Some(vec![(
                    Box::new(|_| true),
                    vec![CompiledVariant {
                        name: "don't-ignore-me".into(),
                        weight: 100,
                        stickiness: None,
                        payload: None,
                        overrides: None,
                    }],
                    "some-toggle".to_string(),
                )]),
                ..CompiledToggle::default()
            },
        );
        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };
        let variant = state.get_variant("some-toggle", &Context::default(), &None);
        assert_eq!(variant.name, "don't-ignore-me".to_string());
    }

    #[test]
    pub fn get_variant_does_not_evaluate_strategy_variants_twice() {
        let strategy_calls = Arc::new(AtomicUsize::new(0));
        let variant_strategy_calls = Arc::new(AtomicUsize::new(0));

        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new({
                    let strategy_calls = strategy_calls.clone();
                    move |_| {
                        strategy_calls.fetch_add(1, Ordering::Relaxed);
                        false
                    }
                }),
                variants: vec![],
                compiled_variant_strategy: Some(vec![(
                    Box::new({
                        let variant_strategy_calls = variant_strategy_calls.clone();
                        move |_| {
                            variant_strategy_calls.fetch_add(1, Ordering::Relaxed);
                            true
                        }
                    }),
                    vec![CompiledVariant {
                        name: "strategy-variant".into(),
                        weight: 100,
                        stickiness: None,
                        payload: None,
                        overrides: None,
                    }],
                    "some-toggle".to_string(),
                )]),
                ..CompiledToggle::default()
            },
        );
        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        let variant = state.get_variant("some-toggle", &Context::default(), &None);

        assert_eq!(variant.name, "strategy-variant".to_string());
        assert_eq!(strategy_calls.load(Ordering::Relaxed), 0);
        assert_eq!(variant_strategy_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn strategy_variants_respect_toggles_being_disabled() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: false,
                compiled_strategy: Box::new(|_| true),
                variants: vec![],
                compiled_variant_strategy: Some(vec![(
                    Box::new(|_| true),
                    vec![CompiledVariant {
                        name: "".into(),
                        weight: 100,
                        stickiness: None,
                        payload: None,
                        overrides: None,
                    }],
                    "some-toggle".to_string(),
                )]),
                ..CompiledToggle::default()
            },
        );
        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };
        let variant = state.get_variant("some-toggle", &Context::default(), &None);
        assert_eq!(variant.name, "disabled".to_string());
    }

    #[test]
    pub fn empty_strategy_variants_do_not_block_non_strategy_variants_from_working() {
        let raw_state = r#"
        {
            "version": 2,
            "features": [
                {
                    "name": "toggle1",
                    "type": "release",
                    "enabled": true,
                    "project": "TestProject20",
                    "stale": false,
                    "strategies": [
                        {
                            "name": "flexibleRollout",
                            "constraints": [],
                            "parameters": {
                                "groupId": "toggle1",
                                "rollout": "100",
                                "stickiness": "default"
                            },
                            "variants": []
                        }
                    ],
                    "variants": [
                        {
                            "name": "another",
                            "weight": 1000,
                            "overrides": [],
                            "stickiness": "default",
                            "weightType": "variable"
                        }
                    ],
                    "description": null,
                    "impressionData": false
                }
            ],
            "query": {
                "environment": "development",
                "inlineSegmentConstraints": true
            },
            "meta": {
                "revisionId": 12137,
                "etag": "\"76d8bb0e:12137\"",
                "queryHash": "76d8bb0e"
            }
        }
        "#;

        let feature_set: UpdateMessage =
            UpdateMessage::FullResponse(serde_json::from_str(raw_state).unwrap());
        let engine = EngineState::default();
        let context = Context {
            user_id: Some("7".into()),
            ..Context::default()
        };

        let warnings = engine.take_state(feature_set);

        let results = engine.resolve_all(&context, &None);
        let targeted_toggle = results.unwrap().get("toggle1").unwrap().clone();

        assert!(targeted_toggle.enabled);
        assert_eq!(targeted_toggle.variant.name, "another");
        assert!(warnings.is_none());
    }

    #[test]
    pub fn inverted_list_constraint_still_invert_when_context_field_missing() {
        let raw_state = r#"
        {
            "version": 2,
            "features": [
                {
                    "name": "toggle1",
                    "type": "release",
                    "enabled": true,
                    "project": "TestProject20",
                    "stale": false,
                    "strategies": [
                        {
                            "name": "flexibleRollout",
                            "constraints": [
                                {
                                "contextName": "missing_field",
                                "operator": "IN",
                                "values": [
                                    "17"
                                ],
                                "inverted": true,
                                "caseInsensitive": false
                                }
                            ],
                            "parameters": {
                                "groupId": "toggle1",
                                "rollout": "100",
                                "stickiness": "default"
                            },
                            "variants": []
                        }
                    ],
                    "variants": [
                        {
                            "name": "another",
                            "weight": 1000,
                            "overrides": [],
                            "stickiness": "default",
                            "weightType": "variable"
                        }
                    ],
                    "description": null,
                    "impressionData": false
                }
            ],
            "query": {
                "environment": "development",
                "inlineSegmentConstraints": true
            },
            "meta": {
                "revisionId": 12137,
                "etag": "\"76d8bb0e:12137\"",
                "queryHash": "76d8bb0e"
            }
        }
        "#;

        let feature_set: UpdateMessage =
            UpdateMessage::FullResponse(serde_json::from_str(raw_state).unwrap());
        let engine = EngineState::default();
        let context = Context {
            user_id: Some("7".into()),
            ..Context::default()
        };

        let warnings = engine.take_state(feature_set);
        let enabled = engine
            .check_enabled(&EnrichedContext::from(&context, "toggle1", None))
            .unwrap();

        assert!(enabled);
        assert!(warnings.is_none());
    }

    #[test]
    pub fn inverted_numerical_constraint_still_invert_when_context_field_missing() {
        let raw_state = r#"
        {
            "version": 2,
            "features": [
                {
                    "name": "toggle1",
                    "type": "release",
                    "enabled": true,
                    "project": "TestProject20",
                    "stale": false,
                    "strategies": [
                        {
                            "name": "flexibleRollout",
                            "constraints": [
                                {
                                "contextName": "missing_field",
                                "operator": "NUM_EQ",
                                "value": "17",
                                "inverted": true,
                                "caseInsensitive": false
                                }
                            ],
                            "parameters": {
                                "groupId": "toggle1",
                                "rollout": "100",
                                "stickiness": "default"
                            },
                            "variants": []
                        }
                    ],
                    "variants": [
                        {
                            "name": "another",
                            "weight": 1000,
                            "overrides": [],
                            "stickiness": "default",
                            "weightType": "variable"
                        }
                    ],
                    "description": null,
                    "impressionData": false
                }
            ],
            "query": {
                "environment": "development",
                "inlineSegmentConstraints": true
            },
            "meta": {
                "revisionId": 12137,
                "etag": "\"76d8bb0e:12137\"",
                "queryHash": "76d8bb0e"
            }
        }
        "#;

        let feature_set: UpdateMessage =
            UpdateMessage::FullResponse(serde_json::from_str(raw_state).unwrap());
        let engine = EngineState::default();
        let context = Context {
            user_id: Some("7".into()),
            ..Context::default()
        };

        let warnings = engine.take_state(feature_set);
        let enabled = engine
            .check_enabled(&EnrichedContext::from(&context, "toggle1", None))
            .unwrap();

        assert!(enabled);
        assert!(warnings.is_none());
    }

    #[test]
    pub fn parent_flags_are_consulted_for_get_variant() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![CompiledVariant {
                    name: "enabled-variant".into(),
                    weight: 100,
                    stickiness: None,
                    payload: None,
                    overrides: None,
                }],
                dependencies: vec![FeatureDependency {
                    feature: "parent-flag".into(),
                    enabled: Some(true),
                    variants: Some(vec!["don't-ignore-me".into()]),
                }],
                ..CompiledToggle::default()
            },
        );

        compiled_state.insert(
            "parent-flag".to_string(),
            CompiledToggle {
                name: "parent-flag".into(),
                enabled: false,
                compiled_strategy: Box::new(|_| true),
                variants: vec![],
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        let blank_context = Context::default();

        let variant = state.get_variant("some-toggle", &blank_context, &None);

        assert_eq!(variant.name, "disabled");
    }

    #[test]
    pub fn strategy_variants_are_selected_over_base_variants_if_present_and_also_when_previous_failing_strategy_has_none(
    ) {
        let raw_state = r#"
      {
          "version": 2,
          "features": [
              {
                  "name": "toggle1",
                  "type": "release",
                  "enabled": true,
                  "project": "TestProject20",
                  "stale": false,
                  "strategies": [
                      {
                          "name": "flexibleRollout",
                          "constraints": [
                            {
                              "contextName": "userId",
                              "operator": "IN",
                              "values": [
                                "17"
                              ],
                              "inverted": false,
                              "caseInsensitive": false
                            }
                          ],
                          "parameters": {
                              "groupId": "toggle1",
                              "rollout": "100",
                              "stickiness": "default"
                          },
                          "variants": []
                      },
                      {
                        "name": "flexibleRollout",
                        "constraints": [],
                        "parameters": {
                            "groupId": "toggle1",
                            "rollout": "100",
                            "stickiness": "default"
                        },
                        "variants": [
                          {
                            "name": "theselectedone",
                            "weight": 1000,
                            "overrides": [],
                            "stickiness": "default",
                            "weightType": "variable"
                          }
                      ]
                    }
                ],
                  "variants": [
                      {
                          "name": "notselected",
                          "weight": 1000,
                          "overrides": [],
                          "stickiness": "default",
                          "weightType": "variable"
                      }
                  ],
                  "description": null,
                  "impressionData": false
              }
          ],
          "query": {
              "environment": "development",
              "inlineSegmentConstraints": true
          },
          "meta": {
              "revisionId": 12137,
              "etag": "\"76d8bb0e:12137\"",
              "queryHash": "76d8bb0e"
          }
      }
      "#;

        let feature_set: UpdateMessage =
            UpdateMessage::FullResponse(serde_json::from_str(raw_state).unwrap());
        let engine = EngineState::default();
        let context = Context {
            ..Context::default()
        };

        let warnings = engine.take_state(feature_set);

        let results = engine.resolve_all(&context, &None);
        let targeted_toggle = results.unwrap().get("toggle1").unwrap().clone();

        assert!(targeted_toggle.enabled);
        assert_eq!(targeted_toggle.variant.name, "theselectedone");
        assert!(warnings.is_none());
    }

    #[test]
    fn invalid_toggles_do_not_affect_other_toggles() {
        let raw_state = r#"
        {
            "version": 2,
            "features": [
              {
                "name": "Should_always_be_off",
                "enabled": true,
                "strategies": [
                  {
                    "name": "userWithId",
                    "parameters": {
                      "userIds": "[\"this\",\"is\",\"broken\"]"
                    }
                  }
                ]
              },
              {
                "name": "This_should_be_okay",
                "enabled": true,
                "strategies": [
                  {
                    "name": "userWithId",
                    "parameters": {
                      "userIds": "this,is,okay"
                    }
                  }
                ]
              }
            ]
          }
        "#;

        let feature_set: UpdateMessage =
            UpdateMessage::FullResponse(serde_json::from_str(raw_state).unwrap());
        let engine = EngineState::default();

        let warnings = engine.take_state(feature_set);

        let context = Context {
            user_id: Some("okay".into()),
            ..Context::default()
        };

        assert!(!engine.is_enabled("Should_always_be_off", &context, &None));
        assert!(engine.is_enabled("This_should_be_okay", &context, &None));
        println!("{:?}", warnings);
        assert!(warnings.is_none());
    }

    #[test]
    fn get_state_returns_default_when_empty() {
        let engine = EngineState::default();
        let state = engine.get_state();

        assert!(state.features.is_empty());
        assert_eq!(state.version, 2);
    }

    #[test]
    fn get_state_returns_previous_state_when_loaded() {
        use unleash_types::client_features::{ClientFeature, ClientFeatures, Strategy};

        let engine = EngineState::default();
        let client_features = ClientFeatures {
            features: vec![ClientFeature {
                name: "test-feature".into(),
                enabled: true,
                strategies: Some(vec![Strategy {
                    name: "default".into(),
                    constraints: None,
                    parameters: None,
                    segments: None,
                    sort_order: None,
                    variants: None,
                }]),
                ..Default::default()
            }],
            version: 2,
            ..Default::default()
        };

        engine.take_state(UpdateMessage::FullResponse(client_features));
        let state = engine.get_state();

        assert_eq!(state.version, 2);
        assert_eq!(state.features.len(), 1);
        assert_eq!(state.features[0].name, "test-feature");
        assert_eq!(state.features[0].enabled, true);
    }

    #[test]
    fn a_variant_with_zero_weight_can_never_be_selected() {
        let mut compiled_state = AHashMap::new();
        compiled_state.insert(
            "some-toggle".to_string(),
            CompiledToggle {
                name: "some-toggle".into(),
                enabled: true,
                compiled_strategy: Box::new(|_| true),
                variants: vec![
                    CompiledVariant {
                        name: "zero-weight-variant".into(),
                        weight: 0,
                        stickiness: None,
                        payload: None,
                        overrides: None,
                    },
                    CompiledVariant {
                        name: "full-weight-variant".into(),
                        weight: 1,
                        stickiness: None,
                        payload: None,
                        overrides: None,
                    },
                ],
                ..CompiledToggle::default()
            },
        );

        let state = EngineState {
            compiled_state: ArcSwapOption::from(Some(Arc::new(compiled_state))),
            ..Default::default()
        };

        for _ in 0..10 {
            let variant = state.get_variant("some-toggle", &Context::default(), &None);
            assert_eq!(variant.name, "full-weight-variant".to_string());
        }
    }

    #[test]
    fn engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EngineState>();
    }
}

#[cfg(test)]
#[cfg(feature = "advanced-rules")]
mod advanced_rule_tests {

    use super::*;
    use unleash_types::client_features::Strategy;

    #[test]
    fn engine_evaluates_segment_rules() {
        let engine = EngineState::default();
        engine.apply_client_features(ClientFeatures {
            features: vec![
                ClientFeature {
                    name: "parent".into(),
                    enabled: true,
                    enabled_rule: Some(r#"external_rule["allowed"]"#.into()),
                    ..Default::default()
                },
                ClientFeature {
                    name: "child".into(),
                    enabled: true,
                    dependencies: Some(vec![FeatureDependency {
                        feature: "parent".into(),
                        enabled: Some(true),
                        variants: None,
                    }]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        engine.segment_rules.store(Arc::new(HashMap::from([
            (
                "allowed".into(),
                compile_rule(r#"external_rule["allowed_user"]"#).unwrap(),
            ),
            (
                "allowed_user".into(),
                compile_rule(r#"user_id in ["alice"]"#).unwrap(),
            ),
        ])));

        let alice = Context {
            user_id: Some("alice".into()),
            ..Default::default()
        };
        assert!(engine.is_enabled("parent", &alice, &None));
        assert!(engine.is_enabled("child", &alice, &None));
        assert!(!engine.is_enabled("parent", &Context::default(), &None));
        assert!(engine.get_variant("parent", &alice, &None).feature_enabled);

        let empty_rules = HashMap::new();
        let context = EnrichedContext {
            segment_rules: Some(&empty_rules),
            ..EnrichedContext::from(&alice, "child", None)
        };
        assert_eq!(engine.check_enabled(&context), Some(false));
    }

    #[test]
    fn test_grammar_rules_are_preferred_over_base_strategies() {
        let engine = EngineState::default();

        let always_on_strategy = Strategy {
            name: "default".into(),
            constraints: None,
            parameters: None,
            segments: None,
            sort_order: None,
            variants: None,
        };

        let client_features = ClientFeatures {
            features: vec![
                ClientFeature {
                    name: "contains-an-enabled-rule-disabling-the-flag".into(),
                    enabled: true,
                    strategies: Some(vec![always_on_strategy.clone()]),
                    enabled_rule: Some("false".into()),
                    ..Default::default()
                },
                ClientFeature {
                    name: "contains-no-enabled-rule".into(),
                    enabled: true,
                    strategies: Some(vec![always_on_strategy.clone()]),
                    ..Default::default()
                },
            ],
            version: 2,
            ..Default::default()
        };

        engine.take_state(UpdateMessage::FullResponse(client_features));

        assert!(!engine.is_enabled(
            "contains-an-enabled-rule-disabling-the-flag",
            &Context::default(),
            &None
        ));

        // sanity check that our base strategy actually does enable the flag
        // and the above was not a false negative
        assert!(engine.is_enabled("contains-no-enabled-rule", &Context::default(), &None));
    }
}
