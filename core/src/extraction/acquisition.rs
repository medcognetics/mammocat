//! Positive evidence that an acquisition is unsuitable for preferred views.
use super::tags::*;
use dicom_dictionary_std::tags::{ACQUISITION_DEVICE_PROCESSING_CODE, EXPOSURE_STATUS, GRID};
use dicom_object::InMemDicomObject;

pub(crate) fn acquisition_mode(value: &str) -> &str {
    value
        .strip_suffix("_PLUS")
        .or_else(|| value.strip_suffix("_MINUS"))
        .unwrap_or(value)
}

pub(crate) fn exclusion(dcm: &InMemDicomObject) -> Option<&'static str> {
    let field = |tag| {
        get_string_value(dcm, tag)
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase()
    };
    if matches!(field(EXPOSURE_STATUS).as_str(), "ABORTED" | "FAILED") {
        return Some("failed_exposure");
    }
    let components = get_multi_string_value(dcm, IMAGE_TYPE).unwrap_or_default();
    for value in components.iter().flat_map(|s| s.split('\\')) {
        let value = value.trim().to_ascii_uppercase();
        let mode = acquisition_mode(&value);
        match mode {
            "SUBTRACTION" => return Some("contrast_subtraction"),
            "SPECIMEN" => return Some("specimen"),
            "STEREO" | "STEREO_SCOUT" | "TOMO_SCOUT" | "PRE_FIRE" | "PREFIRE" | "POST_FIRE"
            | "POSTFIRE" | "POST_BIOPSY" | "POSTBIOPSY" | "POST_MARKER" | "POSTMARKER" => {
                return Some("interventional")
            }
            _ => {}
        }
    }
    for token in field(PADDLE_DESCRIPTION).split(|c: char| !c.is_ascii_alphanumeric()) {
        match token {
            "STEREO" | "BIOPSY" => return Some("interventional"),
            "SPECIMEN" => return Some("specimen"),
            _ => {}
        }
    }
    let maker = field(MANUFACTURER);
    let model = field(MANUFACTURER_MODEL_NAME);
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
        name if matches!(
            name.split_once(" ADS_").map_or(name, |(base, _)| base
                .strip_suffix(" VERSION")
                .unwrap_or(base)),
            "SENOGRAPHE ESSENTIAL" | "SENOGRAPH DS"
        ) && maker.starts_with("GE ")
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
