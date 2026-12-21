use toolkit_core::formats::CapabilityMatrix;

#[tauri::command]
fn get_conversion_matrix() -> CapabilityMatrix {
    CapabilityMatrix::default()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|_app| {
            let _ = toolkit_core::io::sweep_default_staging_root();
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![get_conversion_matrix])
        .run(tauri::generate_context!())
        .expect("error while running LocalConvert");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_matrix_serializes_with_expected_camel_case_schema() {
        let matrix = get_conversion_matrix();
        let value = serde_json::to_value(&matrix).expect("serialize CapabilityMatrix");

        let formats = value
            .get("formats")
            .and_then(|v| v.as_array())
            .expect("formats array");
        assert_eq!(formats.len(), 12);

        let first_format = formats.first().expect("first format");
        assert!(first_format.get("displayName").is_some());
        assert!(first_format.get("primaryExtension").is_some());
        assert!(first_format.get("isOutputSupported").is_some());
        assert!(first_format.get("defaultTarget").is_some());
        assert_eq!(
            first_format.get("role").and_then(|v| v.as_str()),
            Some("two_way")
        );

        let pairs = value
            .get("pairs")
            .and_then(|v| v.as_array())
            .expect("pairs array");
        assert_eq!(pairs.len(), 88);

        let first_pair = pairs.first().expect("first pair");
        assert!(first_pair.get("sourceFormat").is_some());
        assert!(first_pair.get("targetFormat").is_some());
        assert!(first_pair.get("sourceRole").is_some());
        assert!(first_pair.get("engineTier").is_some());
        assert!(first_pair.get("configurableOptions").is_some());
        assert_eq!(
            first_pair.get("engineTier").and_then(|v| v.as_str()),
            Some("embedded")
        );
    }
}
