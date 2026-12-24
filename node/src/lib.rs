use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Cursor;
use std::path::PathBuf;

use dicom_object::{FileDicomObject, InMemDicomObject, OpenFileOptions};
use mammocat_core::{
    assess_conventional_orientation as assess_core_conventional_orientation,
    get_preferred_views_filtered_with_study_mode_and_warnings, DbtObjectKind, FilterConfig,
    Laterality, MammogramRecord as CoreMammogramRecord, MammogramType, MammogramView,
    MammographyViewModifier, PreferenceOrder, StudySelectionMode,
    ViewFallbackPolicy as CoreViewFallbackPolicy, ViewModifierPolicy as CoreViewModifierPolicy,
    ViewPosition,
};
use napi::bindgen_prelude::*;
use napi_derive::napi;
use serde::Serialize;

const DEFAULT_PREFERENCE_ORDER: &str = "default";

#[napi(object, js_name = "DicomInputInternal")]
pub struct DicomInput {
    pub path: Option<String>,
    pub bytes: Option<Uint8Array>,
    pub filename: Option<String>,
}

#[napi(object)]
pub struct SelectionOptions {
    #[napi(ts_type = "\"default\" | \"synthetic-2d-first\" | \"tomo-first\"")]
    pub preference_order: Option<String>,
    pub strict: Option<bool>,
    pub view_fallback_policy: Option<ViewFallbackPolicy>,
    pub view_modifier_policy: Option<ViewModifierPolicy>,
}

#[napi(discriminant = "mode", discriminant_case = "kebab-case")]
pub enum ViewFallbackPolicy {
    AllRecognized {
        #[napi(ts_type = "never")]
        allowed_views: Option<Vec<String>>,
    },
    StandardOnly {
        #[napi(ts_type = "never")]
        allowed_views: Option<Vec<String>>,
    },
    AllowList {
        #[napi(ts_type = "(\"ml\" | \"lm\" | \"lmo\" | \"xccl\" | \"xccm\")[]")]
        allowed_views: Vec<String>,
    },
}

#[napi(discriminant = "mode", discriminant_case = "kebab-case")]
pub enum ViewModifierPolicy {
    AllRecognized {
        #[napi(ts_type = "never")]
        allowed_modifiers: Option<Vec<String>>,
    },
    UnmodifiedOnly {
        #[napi(ts_type = "never")]
        allowed_modifiers: Option<Vec<String>>,
    },
    AllowList {
        #[napi(
            ts_type = "(\"cleavage\" | \"axillary-tail\" | \"rolled-lateral\" | \"rolled-medial\" | \"rolled-inferior\" | \"rolled-superior\" | \"implant-displaced\" | \"magnification\" | \"spot-compression\" | \"tangential\" | \"nipple-in-profile\" | \"anterior-compression\" | \"infra-mammary-fold\" | \"axillary-tissue\")[]"
        )]
        allowed_modifiers: Vec<String>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object)]
pub struct PixelSpacing {
    pub row: f64,
    pub column: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object, use_nullable = true)]
pub struct ConventionalOrientationAssessment {
    #[napi(ts_type = "\"matches\" | \"requires_flip\" | \"indeterminate\" | \"not_applicable\"")]
    pub status: String,
    pub expected_components: Option<Vec<String>>,
    pub observed_components: Option<Vec<String>>,
    pub horizontal_flip_required: Option<bool>,
    pub vertical_flip_required: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object, use_nullable = true)]
pub struct MammogramMetadata {
    pub mammogram_type: String,
    pub dbt_object_kind: String,
    pub laterality: String,
    pub view_position: String,
    pub view_modifiers: Vec<String>,
    pub conventional_orientation: ConventionalOrientationAssessment,
    pub image_type: String,
    pub pixel_spacing: Option<PixelSpacing>,
    pub is_for_processing: bool,
    pub has_implant: bool,
    pub is_spot_compression: bool,
    pub is_magnified: bool,
    pub is_implant_displaced: bool,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub number_of_frames: i32,
    pub concatenation_uid: Option<String>,
    pub sop_instance_uid_of_concatenation_source: Option<String>,
    pub is_secondary_capture: bool,
    pub modality: Option<String>,
    pub transfer_syntax_uid: Option<String>,
    pub transfer_syntax_name: Option<String>,
    pub compression_type: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object, use_nullable = true)]
pub struct MammogramRecord {
    pub source: String,
    pub input_index: Option<u32>,
    pub metadata: MammogramMetadata,
    pub study_instance_uid: Option<String>,
    pub series_instance_uid: Option<String>,
    pub sop_instance_uid: Option<String>,
    pub rows: Option<u32>,
    pub columns: Option<u32>,
    pub transfer_syntax_uid: Option<String>,
    pub is_lossy_compressed: bool,
    pub is_implant_displaced: bool,
    pub is_spot_compression: bool,
    pub is_magnified: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object, use_nullable = true)]
pub struct PreferredViewSlots {
    pub rcc: Option<MammogramRecord>,
    pub lcc: Option<MammogramRecord>,
    pub rmlo: Option<MammogramRecord>,
    pub lmlo: Option<MammogramRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object)]
pub struct CandidateDiagnostic {
    pub input_index: u32,
    pub source: String,
    pub status: String,
    pub selected_as: Vec<String>,
    pub filter_reasons: Vec<String>,
    pub metadata: MammogramMetadata,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object, use_nullable = true)]
pub struct InputError {
    pub input_index: u32,
    pub source: Option<String>,
    pub code: String,
    pub message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[napi(object)]
pub struct PreferredViewSelection {
    pub views: PreferredViewSlots,
    pub missing_views: Vec<String>,
    pub warnings: Vec<String>,
    pub input_errors: Vec<InputError>,
    pub candidates: Vec<CandidateDiagnostic>,
}

struct IndexedRecord {
    input_index: u32,
    source: String,
    record: CoreMammogramRecord,
}

enum ResolvedInput {
    Path(String),
    Bytes {
        bytes: Vec<u8>,
        filename: Option<String>,
    },
}

#[napi(
    ts_args_type = "input: DicomInput",
    ts_return_type = "MammogramMetadata"
)]
pub fn extract_metadata(env: Env, input: DicomInput) -> Result<Unknown<'static>> {
    let dcm = read_header(resolve_input(input)?)?;
    let metadata = mammocat_core::MammogramExtractor::extract_file(&dcm).map_err(to_napi_error)?;
    env.to_js_value(&metadata_to_dto(&metadata))
}

#[napi(
    ts_args_type = "input: DicomInput",
    ts_return_type = "ConventionalOrientationAssessment"
)]
pub fn assess_conventional_orientation(env: Env, input: DicomInput) -> Result<Unknown<'static>> {
    let dcm = read_header(resolve_input(input)?)?;
    env.to_js_value(&orientation_to_dto(&assess_core_conventional_orientation(
        &dcm,
    )))
}

fn read_header(input: ResolvedInput) -> Result<FileDicomObject<InMemDicomObject>> {
    let options = OpenFileOptions::new().read_until(mammocat_core::extraction::PIXEL_DATA_TAG);
    match input {
        ResolvedInput::Path(path) => options.open_file(&path).map_err(|error| {
            Error::new(
                Status::GenericFailure,
                format!("Failed to open DICOM file {path}: {error}"),
            )
        }),
        ResolvedInput::Bytes { bytes, .. } => options
            .from_reader(Cursor::new(bytes))
            .map_err(|error| Error::new(Status::GenericFailure, error.to_string())),
    }
}

#[napi(
    ts_args_type = "inputs: DicomInput[], options?: SelectionOptions",
    ts_return_type = "PreferredViewSelection"
)]
pub fn select_preferred_views(
    env: Env,
    inputs: Vec<DicomInput>,
    options: Option<SelectionOptions>,
) -> Result<Unknown<'static>> {
    env.to_js_value(&select_preferred_views_dto(
        inputs,
        options,
        Default::default(),
    )?)
}

#[napi(ts_return_type = "PreferredViewSelection")]
pub fn select_preferred_views_from_directory(
    env: Env,
    path: String,
    options: Option<SelectionOptions>,
) -> Result<Unknown<'static>> {
    let (batch, files) = mammocat_core::dbt::SelectionBatch::directory(&PathBuf::from(&path), true)
        .map_err(to_napi_io_error)?;
    let inputs = files
        .into_iter()
        .map(|file_path| DicomInput {
            path: Some(file_path.display().to_string()),
            bytes: None,
            filename: None,
        })
        .collect();
    env.to_js_value(&select_preferred_views_dto(inputs, options, batch)?)
}

fn select_preferred_views_dto(
    inputs: Vec<DicomInput>,
    options: Option<SelectionOptions>,
    mut batch: mammocat_core::dbt::SelectionBatch,
) -> Result<PreferredViewSelection> {
    let mut records = Vec::new();
    let mut input_errors = Vec::new();

    for (index, input) in inputs.into_iter().enumerate() {
        let input_index = index as u32;
        let resolved_input = resolve_input(input)?;
        let source = source_for_resolved_input(&resolved_input);
        let id = internal_input_id(input_index);
        let record = match resolved_input {
            ResolvedInput::Path(path) => batch.read_file(std::path::Path::new(&path), id),
            ResolvedInput::Bytes { bytes, .. } => batch.read_bytes(&bytes, id),
        };
        match record {
            Ok(record) => {
                records.push(IndexedRecord {
                    input_index,
                    source: source.clone().unwrap_or_default(),
                    record,
                });
            }
            Err(error) => input_errors.push(InputError {
                input_index,
                source,
                code: error_code(&error).to_string(),
                message: error.to_string(),
            }),
        }
    }

    let blocked = batch.blocked_paths();
    records.retain(|entry| {
        if !blocked.contains(&entry.record.file_path) {
            return true;
        }
        input_errors.push(InputError {
            input_index: entry.input_index,
            source: (!entry.source.is_empty()).then(|| entry.source.clone()),
            code: "selection_error".into(),
            message: "incomplete DBT stack".into(),
        });
        false
    });
    input_errors.sort_by_key(|error| error.input_index);
    build_selection(records, input_errors, options)
}

fn internal_input_id(input_index: u32) -> PathBuf {
    PathBuf::from(format!("__mammocat_node_input_{input_index:010}"))
}

fn resolve_input(input: DicomInput) -> Result<ResolvedInput> {
    match (input.path, input.bytes) {
        (Some(path), None) if !path.is_empty() => Ok(ResolvedInput::Path(path)),
        (None, Some(bytes)) => Ok(ResolvedInput::Bytes {
            bytes: bytes.to_vec(),
            filename: input.filename,
        }),
        (Some(_), Some(_)) => Err(invalid_arg(
            "DicomInput must provide either path or bytes, not both",
        )),
        (Some(_), None) => Err(invalid_arg("DicomInput path must not be empty")),
        (None, None) => Err(invalid_arg("DicomInput must provide path or bytes")),
    }
}

fn source_for_resolved_input(input: &ResolvedInput) -> Option<String> {
    match input {
        ResolvedInput::Path(path) => Some(path.clone()),
        ResolvedInput::Bytes { filename, .. } => filename.clone(),
    }
}

fn build_selection(
    records: Vec<IndexedRecord>,
    input_errors: Vec<InputError>,
    options: Option<SelectionOptions>,
) -> Result<PreferredViewSelection> {
    let preference_order = preference_order_from_options(options.as_ref())?;
    let filter_config = views_filter(preference_order, options.as_ref())?;
    let study_selection_mode = StudySelectionMode::from_strict(
        options
            .as_ref()
            .and_then(|opts| opts.strict)
            .unwrap_or(false),
    );
    let core_records: Vec<CoreMammogramRecord> = records
        .iter()
        .map(|indexed| indexed.record.clone())
        .collect();

    let (selection, warnings) = match get_preferred_views_filtered_with_study_mode_and_warnings(
        &core_records,
        &filter_config,
        preference_order,
        study_selection_mode,
    ) {
        Ok(result) => result,
        Err(error) => {
            return Ok(empty_selection(
                input_errors,
                records,
                vec![format!("Selection failed: {error}")],
                &filter_config,
            ));
        }
    };

    let selected_lookup = selected_view_lookup(&selection);
    let views = PreferredViewSlots {
        rcc: selected_record_for_view(&selection, &records, Laterality::Right, ViewPosition::Cc),
        lcc: selected_record_for_view(&selection, &records, Laterality::Left, ViewPosition::Cc),
        rmlo: selected_record_for_view(&selection, &records, Laterality::Right, ViewPosition::Mlo),
        lmlo: selected_record_for_view(&selection, &records, Laterality::Left, ViewPosition::Mlo),
    };
    let missing_views = missing_views(&views);
    let candidates = candidate_diagnostics(&records, &selected_lookup, &filter_config);

    Ok(PreferredViewSelection {
        views,
        missing_views,
        warnings: warnings
            .iter()
            .map(|warning| warning.message().to_string())
            .collect(),
        input_errors,
        candidates,
    })
}

fn empty_selection(
    input_errors: Vec<InputError>,
    records: Vec<IndexedRecord>,
    warnings: Vec<String>,
    filter_config: &FilterConfig,
) -> PreferredViewSelection {
    let views = PreferredViewSlots {
        rcc: None,
        lcc: None,
        rmlo: None,
        lmlo: None,
    };
    let missing_views = missing_views(&views);

    PreferredViewSelection {
        views,
        missing_views,
        warnings,
        input_errors,
        candidates: candidate_diagnostics(&records, &HashMap::new(), filter_config),
    }
}

fn views_filter(
    preference_order: PreferenceOrder,
    options: Option<&SelectionOptions>,
) -> Result<FilterConfig> {
    let allowed_types = match preference_order {
        PreferenceOrder::TomoFirst => HashSet::from([
            MammogramType::Ffdm,
            MammogramType::Synth,
            MammogramType::DbtMip,
            MammogramType::Sfm,
            MammogramType::Tomo,
        ]),
        PreferenceOrder::Default | PreferenceOrder::Synthetic2dFirst => HashSet::from([
            MammogramType::Ffdm,
            MammogramType::Synth,
            MammogramType::DbtMip,
            MammogramType::Sfm,
        ]),
    };
    let allowed_dbt_object_kinds = match preference_order {
        PreferenceOrder::TomoFirst => HashSet::from([
            DbtObjectKind::None,
            DbtObjectKind::Volume,
            DbtObjectKind::Slice,
            DbtObjectKind::Unknown,
        ]),
        PreferenceOrder::Default | PreferenceOrder::Synthetic2dFirst => {
            HashSet::from([DbtObjectKind::None])
        }
    };

    Ok(FilterConfig::default()
        .with_allowed_types(allowed_types)
        .with_allowed_dbt_object_kinds(allowed_dbt_object_kinds)
        .with_view_fallback_policy(view_fallback_policy_from_options(options)?)
        .with_view_modifier_policy(view_modifier_policy_from_options(options)?))
}

fn view_fallback_policy_from_options(
    options: Option<&SelectionOptions>,
) -> Result<CoreViewFallbackPolicy> {
    let Some(policy) = options.and_then(|options| options.view_fallback_policy.as_ref()) else {
        return Ok(CoreViewFallbackPolicy::AllRecognized);
    };
    match policy {
        ViewFallbackPolicy::AllRecognized { allowed_views } => {
            require_omitted(allowed_views, "allowedViews", "all-recognized")?;
            Ok(CoreViewFallbackPolicy::AllRecognized)
        }
        ViewFallbackPolicy::StandardOnly { allowed_views } => {
            require_omitted(allowed_views, "allowedViews", "standard-only")?;
            Ok(CoreViewFallbackPolicy::StandardOnly)
        }
        ViewFallbackPolicy::AllowList { allowed_views } => {
            let allowed = allowed_views
                .iter()
                .map(|value| parse_fallback_view(value))
                .collect::<Result<BTreeSet<_>>>()?;
            Ok(CoreViewFallbackPolicy::AllowList(allowed))
        }
    }
}

fn view_modifier_policy_from_options(
    options: Option<&SelectionOptions>,
) -> Result<CoreViewModifierPolicy> {
    let Some(policy) = options.and_then(|options| options.view_modifier_policy.as_ref()) else {
        return Ok(CoreViewModifierPolicy::AllRecognized);
    };
    match policy {
        ViewModifierPolicy::AllRecognized { allowed_modifiers } => {
            require_omitted(allowed_modifiers, "allowedModifiers", "all-recognized")?;
            Ok(CoreViewModifierPolicy::AllRecognized)
        }
        ViewModifierPolicy::UnmodifiedOnly { allowed_modifiers } => {
            require_omitted(allowed_modifiers, "allowedModifiers", "unmodified-only")?;
            Ok(CoreViewModifierPolicy::UnmodifiedOnly)
        }
        ViewModifierPolicy::AllowList { allowed_modifiers } => {
            let allowed = allowed_modifiers
                .iter()
                .map(|value| parse_view_modifier(value))
                .collect::<Result<BTreeSet<_>>>()?;
            Ok(CoreViewModifierPolicy::AllowList(allowed))
        }
    }
}

fn require_omitted<T>(value: &Option<T>, field: &str, mode: &str) -> Result<()> {
    if value.is_some() {
        return Err(invalid_arg(format!(
            "{field} must be omitted when policy mode is {mode}"
        )));
    }
    Ok(())
}

fn parse_fallback_view(value: &str) -> Result<ViewPosition> {
    match value {
        "ml" => Ok(ViewPosition::Ml),
        "lm" => Ok(ViewPosition::Lm),
        "lmo" => Ok(ViewPosition::Lmo),
        "xccl" => Ok(ViewPosition::Xccl),
        "xccm" => Ok(ViewPosition::Xccm),
        value => Err(invalid_arg(format!(
            "Unsupported fallback view '{value}'. Expected ml, lm, lmo, xccl, or xccm"
        ))),
    }
}

fn parse_view_modifier(value: &str) -> Result<MammographyViewModifier> {
    match value {
        "cleavage" => Ok(MammographyViewModifier::Cleavage),
        "axillary-tail" => Ok(MammographyViewModifier::AxillaryTail),
        "rolled-lateral" => Ok(MammographyViewModifier::RolledLateral),
        "rolled-medial" => Ok(MammographyViewModifier::RolledMedial),
        "rolled-inferior" => Ok(MammographyViewModifier::RolledInferior),
        "rolled-superior" => Ok(MammographyViewModifier::RolledSuperior),
        "implant-displaced" => Ok(MammographyViewModifier::ImplantDisplaced),
        "magnification" => Ok(MammographyViewModifier::Magnification),
        "spot-compression" => Ok(MammographyViewModifier::SpotCompression),
        "tangential" => Ok(MammographyViewModifier::Tangential),
        "nipple-in-profile" => Ok(MammographyViewModifier::NippleInProfile),
        "anterior-compression" => Ok(MammographyViewModifier::AnteriorCompression),
        "infra-mammary-fold" => Ok(MammographyViewModifier::InfraMammaryFold),
        "axillary-tissue" => Ok(MammographyViewModifier::AxillaryTissue),
        value => Err(invalid_arg(format!(
            "Unsupported view modifier '{value}'. Expected a recognized CID 4015 modifier"
        ))),
    }
}

fn preference_order_from_options(options: Option<&SelectionOptions>) -> Result<PreferenceOrder> {
    match options
        .and_then(|opts| opts.preference_order.as_deref())
        .unwrap_or(DEFAULT_PREFERENCE_ORDER)
    {
        "default" => Ok(PreferenceOrder::Default),
        "synthetic-2d-first" => Ok(PreferenceOrder::Synthetic2dFirst),
        "tomo-first" => Ok(PreferenceOrder::TomoFirst),
        value => Err(invalid_arg(format!(
            "Unsupported preferenceOrder '{value}'. Expected default, synthetic-2d-first, or tomo-first"
        ))),
    }
}

fn selected_record_for_view(
    selection: &HashMap<MammogramView, Option<CoreMammogramRecord>>,
    records: &[IndexedRecord],
    laterality: Laterality,
    view_position: ViewPosition,
) -> Option<MammogramRecord> {
    let view = MammogramView::new(laterality, view_position);
    let selected = selection.get(&view).and_then(Option::as_ref)?;
    let indexed = records
        .iter()
        .find(|indexed| record_key(&indexed.record) == record_key(selected))?;
    Some(record_to_dto(
        selected,
        indexed.source.clone(),
        Some(indexed.input_index),
    ))
}

fn selected_view_lookup(
    selection: &HashMap<MammogramView, Option<CoreMammogramRecord>>,
) -> HashMap<RecordKey, Vec<String>> {
    let mut lookup: HashMap<RecordKey, Vec<String>> = HashMap::new();
    for (view, selected) in selection {
        if let Some(record) = selected {
            lookup
                .entry(record_key(record))
                .or_default()
                .push(view.to_string());
        }
    }
    lookup
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RecordKey {
    internal_input_id: PathBuf,
}

fn record_key(record: &CoreMammogramRecord) -> RecordKey {
    RecordKey {
        internal_input_id: record.file_path.clone(),
    }
}

fn missing_views(views: &PreferredViewSlots) -> Vec<String> {
    let mut missing = Vec::new();
    if views.rcc.is_none() {
        missing.push("rcc".to_string());
    }
    if views.lcc.is_none() {
        missing.push("lcc".to_string());
    }
    if views.rmlo.is_none() {
        missing.push("rmlo".to_string());
    }
    if views.lmlo.is_none() {
        missing.push("lmlo".to_string());
    }
    missing
}

fn candidate_diagnostics(
    records: &[IndexedRecord],
    selected_lookup: &HashMap<RecordKey, Vec<String>>,
    filter_config: &FilterConfig,
) -> Vec<CandidateDiagnostic> {
    records
        .iter()
        .map(|indexed| {
            let selected_as = selected_lookup
                .get(&record_key(&indexed.record))
                .cloned()
                .unwrap_or_default();
            let filter_reasons = filter_reasons(&indexed.record, filter_config);
            let status = if !selected_as.is_empty() {
                "selected"
            } else if !filter_reasons.is_empty() {
                "excluded"
            } else {
                "unused"
            };

            CandidateDiagnostic {
                input_index: indexed.input_index,
                source: indexed.source.clone(),
                status: status.to_string(),
                selected_as,
                filter_reasons,
                metadata: metadata_to_dto(&indexed.record.metadata),
            }
        })
        .collect()
}

fn filter_reasons(record: &CoreMammogramRecord, filter_config: &FilterConfig) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some(allowed_types) = &filter_config.allowed_types {
        if !allowed_types.contains(&record.metadata.mammogram_type) {
            reasons.push("allowedTypes".to_string());
        }
    }
    if let Some(allowed_kinds) = &filter_config.allowed_dbt_object_kinds {
        if !allowed_kinds.contains(&record.metadata.dbt_object_kind) {
            reasons.push("allowedDbtObjectKinds".to_string());
        }
    }
    if filter_config.exclude_implants && record.metadata.has_implant {
        reasons.push("excludeImplants".to_string());
    }
    if !filter_config
        .view_fallback_policy
        .allows(record.metadata.view_position)
    {
        reasons.push("viewFallbackPolicy".to_string());
    }
    if !filter_config
        .view_modifier_policy
        .allows(&record.metadata.view_modifiers)
    {
        reasons.push("viewModifierPolicy".to_string());
    }
    if filter_config.exclude_for_processing && record.metadata.is_for_processing {
        reasons.push("excludeForProcessing".to_string());
    }
    if filter_config.exclude_secondary_capture && record.metadata.is_secondary_capture {
        reasons.push("excludeSecondaryCapture".to_string());
    }
    if filter_config.exclude_non_mg_modality {
        match record.metadata.modality.as_deref() {
            Some("MG") => {}
            Some(_) => reasons.push("excludeNonMgModality".to_string()),
            None => reasons.push("missingModality".to_string()),
        }
    }
    if filter_config.exclude_lossy_compressed && record.is_lossy_compressed {
        reasons.push("excludeLossyCompressed".to_string());
    }
    reasons
}

fn record_to_dto(
    record: &CoreMammogramRecord,
    source: String,
    input_index: Option<u32>,
) -> MammogramRecord {
    MammogramRecord {
        source,
        input_index,
        metadata: metadata_to_dto(&record.metadata),
        study_instance_uid: record.study_instance_uid.clone(),
        series_instance_uid: record.series_instance_uid.clone(),
        sop_instance_uid: record.sop_instance_uid.clone(),
        rows: record.rows.map(u32::from),
        columns: record.columns.map(u32::from),
        transfer_syntax_uid: record.transfer_syntax_uid.clone(),
        is_lossy_compressed: record.is_lossy_compressed,
        is_implant_displaced: record.is_implant_displaced(),
        is_spot_compression: record.is_spot_compression(),
        is_magnified: record.is_magnified(),
    }
}

fn metadata_to_dto(metadata: &mammocat_core::MammogramMetadata) -> MammogramMetadata {
    MammogramMetadata {
        mammogram_type: metadata.mammogram_type.serialized_name().to_string(),
        dbt_object_kind: metadata.dbt_object_kind.to_string(),
        laterality: metadata.laterality.simple_name().to_string(),
        view_position: metadata.view_position.simple_name().to_string(),
        view_modifiers: metadata
            .view_modifiers
            .iter()
            .map(ToString::to_string)
            .collect(),
        conventional_orientation: orientation_to_dto(&metadata.conventional_orientation),
        image_type: metadata.image_type.to_string(),
        pixel_spacing: metadata.pixel_spacing.map(|spacing| PixelSpacing {
            row: spacing.row,
            column: spacing.col,
        }),
        is_for_processing: metadata.is_for_processing,
        has_implant: metadata.has_implant,
        is_spot_compression: metadata.is_spot_compression(),
        is_magnified: metadata.is_magnified(),
        is_implant_displaced: metadata.is_implant_displaced(),
        manufacturer: metadata.manufacturer.clone(),
        model: metadata.model.clone(),
        number_of_frames: metadata.number_of_frames,
        concatenation_uid: metadata.concatenation_uid.clone(),
        sop_instance_uid_of_concatenation_source: metadata
            .sop_instance_uid_of_concatenation_source
            .clone(),
        is_secondary_capture: metadata.is_secondary_capture,
        modality: metadata.modality.clone(),
        transfer_syntax_uid: metadata.transfer_syntax_uid.clone(),
        transfer_syntax_name: metadata.transfer_syntax_name.clone(),
        compression_type: metadata.compression_type.clone(),
    }
}

fn orientation_to_dto(
    assessment: &mammocat_core::ConventionalOrientationAssessment,
) -> ConventionalOrientationAssessment {
    ConventionalOrientationAssessment {
        status: assessment.status.as_str().to_string(),
        expected_components: assessment.expected_components.clone(),
        observed_components: assessment.observed_components.clone(),
        horizontal_flip_required: assessment.horizontal_flip_required,
        vertical_flip_required: assessment.vertical_flip_required,
    }
}

fn error_code(error: &mammocat_core::MammocatError) -> &'static str {
    match error {
        mammocat_core::MammocatError::DicomError(_) => "dicom_error",
        mammocat_core::MammocatError::TagNotFound(_) => "tag_not_found",
        mammocat_core::MammocatError::InvalidValue(_) => "invalid_value",
        mammocat_core::MammocatError::ExtractionError(_) => "extraction_error",
        mammocat_core::MammocatError::SelectionError(_) => "selection_error",
        mammocat_core::MammocatError::IoError(_) => "io_error",
    }
}

fn to_napi_error(error: mammocat_core::MammocatError) -> Error {
    Error::new(Status::GenericFailure, error.to_string())
}

fn to_napi_io_error(error: std::io::Error) -> Error {
    Error::new(Status::GenericFailure, error.to_string())
}

fn invalid_arg(message: impl Into<String>) -> Error {
    Error::new(Status::InvalidArg, message.into())
}
