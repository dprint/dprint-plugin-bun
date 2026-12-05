use super::configuration::Configuration;
use super::configuration::resolve_config;

use bumpalo::Bump;
use dprint_core::configuration::ConfigKeyMap;
use dprint_core::configuration::GlobalConfiguration;
use dprint_core::generate_plugin_code;
use dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::FileEncoding;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::PluginInfo;
use dprint_core::plugins::PluginResolveConfigurationResult;
use dprint_core::plugins::SyncFormatRequest;
use dprint_core::plugins::SyncHostFormatRequest;
use dprint_core::plugins::SyncPluginHandler;
use dprint_core::plugins::decode_file_bytes_in;

struct BunPluginHandler;

impl SyncPluginHandler<Configuration> for BunPluginHandler {
  fn resolve_config(
    &mut self,
    config: ConfigKeyMap,
    global_config: &GlobalConfiguration,
  ) -> PluginResolveConfigurationResult<Configuration> {
    let result = resolve_config(config, global_config);
    PluginResolveConfigurationResult {
      file_matching: FileMatchingInfo {
        file_extensions: crate::file_extensions(&result.config),
        file_names: crate::file_names(&result.config),
        additive: false,
      },
      config: result.config,
      diagnostics: result.diagnostics,
    }
  }

  fn check_config_updates(&self, _message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, FormatError> {
    Ok(Vec::new())
  }

  fn plugin_info(&mut self) -> PluginInfo {
    let version = env!("CARGO_PKG_VERSION").to_string();
    PluginInfo {
      name: env!("CARGO_PKG_NAME").to_string(),
      version: version.clone(),
      config_key: "bun".to_string(),
      help_url: "https://dprint.dev/plugins/bun".to_string(),
      config_schema_url: format!(
        "https://plugins.dprint.dev/dprint/dprint-plugin-bun/{}/schema.json",
        version
      ),
      update_url: Some("https://plugins.dprint.dev/dprint/dprint-plugin-bun/latest.json".to_string()),
      supports_range_formatting: true,
      skip_stable_format: false,
    }
  }

  fn license_text(&mut self) -> String {
    std::str::from_utf8(include_bytes!("../LICENSE")).unwrap().into()
  }

  #[inline(always)]
  fn format(
    &mut self,
    request: SyncFormatRequest<Configuration>,
    _format_with_host: impl FnMut(SyncHostFormatRequest) -> FormatResult,
  ) -> FormatResult {
    // borrows the bytes, since moving them out of the request keeps the cancellation token in the
    // Wasm module, which then imports host_has_cancelled
    let bump = Bump::new();
    let (text, encoding) = decode_file_bytes_in(&request.file_bytes, &bump)?;
    let range = request.range.map(|range| encoding.text_range(&text, range));
    // formatting the whole file removes a UTF-8 byte order mark, but formatting a range
    // only changes the range
    let removes_utf8_bom = range.is_none() && encoding == FileEncoding::Utf8Bom;
    let maybe_text = super::format_range(request.file_path, text, range, request.config)?;
    if removes_utf8_bom {
      // the file changes even when the text is already formatted, since the mark is removed
      let text = maybe_text.unwrap_or_else(|| text.to_string());
      return Ok(Some(FileEncoding::Utf8.encode(text)));
    }
    Ok(maybe_text.map(|t| encoding.encode(t)))
  }
}

generate_plugin_code!(BunPluginHandler, BunPluginHandler);
