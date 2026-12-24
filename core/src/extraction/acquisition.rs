//! Positive evidence that an acquisition is unsuitable for preferred views.
use super::tags::*;
use dicom_dictionary_std::tags::{
    ACQUISITION_DEVICE_PROCESSING_CODE, BIOPSY_TARGET_SEQUENCE, EXPOSURE_STATUS,
    FRAME_PIXEL_DATA_PROPERTIES_SEQUENCE, FRAME_TYPE, GRID, PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
    X_RAY3_D_ACQUISITION_SEQUENCE, X_RAY3_D_FRAME_TYPE_SEQUENCE,
};
use dicom_object::InMemDicomObject;

pub(crate) fn acquisition_mode(value: &str) -> &str {
    value
        .strip_suffix("_PLUS")
        .or_else(|| value.strip_suffix("_MINUS"))
        .unwrap_or(value)
}

pub(crate) fn exclusion(dcm: &InMemDicomObject) -> Option<&'static str> {
    if get_string_value(dcm, EXPOSURE_STATUS)
        .is_some_and(|s| matches!(s.trim().to_ascii_uppercase().as_str(), "ABORTED" | "FAILED"))
    {
        return Some("failed_exposure");
    }
    acquisition_exclusion(dcm)
}

pub(crate) fn acquisition_exclusion(dcm: &InMemDicomObject) -> Option<&'static str> {
    let field = |tag| {
        get_string_value(dcm, tag)
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase()
    };
    if let Some(reason) = type_exclusion(dcm, IMAGE_TYPE) {
        return Some(reason);
    }
    for item in frame_types(dcm) {
        if let Some(reason) = type_exclusion(item, FRAME_TYPE) {
            return Some(reason);
        }
    }
    for item in std::iter::once(dcm)
        .chain(items(dcm, X_RAY3_D_ACQUISITION_SEQUENCE))
        .chain(items(dcm, SHARED_FUNCTIONAL_GROUPS_SEQUENCE))
        .chain(items(dcm, PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE))
    {
        if !items(
            item,
            dicom_dictionary_std::tags::SPECIMEN_DESCRIPTION_SEQUENCE,
        )
        .is_empty()
        {
            return Some("specimen");
        }
        if !items(item, BIOPSY_TARGET_SEQUENCE).is_empty() {
            return Some("interventional");
        }
        let paddle = get_string_value(item, PADDLE_DESCRIPTION)
            .unwrap_or_default()
            .to_ascii_uppercase();
        for token in paddle.split(|c: char| !c.is_ascii_alphanumeric()) {
            match token {
                "STEREO" | "STEREOTACTIC" | "BIOPSY" => return Some("interventional"),
                "SPECIMEN" => return Some("specimen"),
                _ => {}
            }
        }
    }
    let maker = field(MANUFACTURER);
    let model = field(MANUFACTURER_MODEL_NAME);
    // GE Senographe CESM processing identifies the recombined contrast image.
    let ge_model = model
        .split_once(" ADS_")
        .map_or(model.as_str(), |(base, _)| {
            base.strip_suffix(" VERSION").unwrap_or(base)
        });
    let senographe = maker.starts_with("GE ")
        && matches!(
            ge_model,
            "SENOGRAPHE ESSENTIAL" | "SENOGRAPH DS" | "SENOGRAPHE DS"
        );
    if senographe
        && field(dicom_dictionary_std::tags::ACQUISITION_DEVICE_PROCESSING_DESCRIPTION)
            == "CESM_RECOMBINED"
        && get_multi_string_value(dcm, IMAGE_TYPE).is_some_and(|parts| {
            parts
                .iter()
                .flat_map(|s| s.split('\\'))
                .nth(3)
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("RECOMBINED"))
        })
    {
        return Some("contrast_subtraction");
    }
    match model.as_str() {
        "FDR-3000AWS" if maker == "FUJIFILM CORPORATION" => {
            // Processing codes are device-specific. Do not generalize across models.
            match field(ACQUISITION_DEVICE_PROCESSING_CODE).as_str() {
                "7307" => return Some("specimen"),
                "731C" | "732C" => return Some("interventional"),
                _ => {}
            }
        }
        "XPERT" | "XPERT20" if maker == "KUBTEC" => return Some("specimen"),
        "BIOVISION" | "COREVISION" | "PIXARRAY 100" | "DUAL WIDE CAMERA"
            if maker.starts_with("BIOPTICS") || maker.starts_with("FAXITRON") =>
        {
            return Some("specimen")
        }
        "AFFIRM PRONE BIOPSY SYSTEM" | "DIGITAL STEREOLOC II" => return Some("interventional"),
        "DSM" if maker.starts_with("LORAD") => return Some("interventional"),
        // GE Senographe Essential conformance statement 5415902-5-8EN, p. 67.
        _ if senographe
            && field(GRID) == "NONE"
            && matches!(get_int_value(dcm, NUMBER_OF_FRAMES), None | Some(1))
            && matches!(
                (get_u16_value(dcm, ROWS), get_u16_value(dcm, COLUMNS)),
                (Some(707), Some(989)) | (Some(794), Some(990))
            ) =>
        {
            return Some("interventional")
        }
        _ => {}
    }
    // A conventional view can win the normal resolution order even when
    // another structured field explicitly identifies a specimen.
    super::view_position::has_specimen_view(dcm).then_some("specimen")
}

fn items(dcm: &InMemDicomObject, tag: dicom_core::Tag) -> &[InMemDicomObject] {
    dcm.element(tag)
        .ok()
        .and_then(|e| e.items())
        .unwrap_or_default()
}

pub(crate) fn frame_types(dcm: &InMemDicomObject) -> impl Iterator<Item = &InMemDicomObject> {
    [
        SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
        PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
    ]
    .into_iter()
    .flat_map(|tag| items(dcm, tag))
    .flat_map(|group| {
        items(group, X_RAY3_D_FRAME_TYPE_SEQUENCE)
            .iter()
            .chain(items(group, FRAME_PIXEL_DATA_PROPERTIES_SEQUENCE))
    })
}

fn type_exclusion(dcm: &InMemDicomObject, tag: dicom_core::Tag) -> Option<&'static str> {
    let components = get_multi_string_value(dcm, tag).unwrap_or_default();
    for value in components.iter().flat_map(|s| s.split('\\')) {
        let value = value.trim().to_ascii_uppercase();
        let mode = acquisition_mode(&value);
        match mode {
            "SUBTRACTION" => return Some("contrast_subtraction"),
            "SPECIMEN" => return Some("specimen"),
            "BIOPSY" | "STEREOTACTIC" | "STEREO" | "STEREO_SCOUT" | "TOMO_SCOUT" | "PRE_FIRE"
            | "PREFIRE" | "POST_FIRE" | "POSTFIRE" | "POST_BIOPSY" | "POSTBIOPSY"
            | "POST_MARKER" | "POSTMARKER" => return Some("interventional"),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR};

    #[test]
    fn distinguishes_image_type_components_in_memory() {
        for value in [
            PrimitiveValue::from(r"ORIGINAL\PRIMARY\STEREO_SCOUT"),
            PrimitiveValue::Strs(
                vec!["ORIGINAL".into(), "PRIMARY".into(), "STEREO_SCOUT".into()].into(),
            ),
        ] {
            let mut dcm = InMemDicomObject::new_empty();
            dcm.put(DataElement::new(IMAGE_TYPE, VR::CS, value));
            assert_eq!(exclusion(&dcm), Some("interventional"));
        }
    }
}
