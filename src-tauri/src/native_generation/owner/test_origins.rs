//! Loopback origins and pinned values for tests.

use super::*;

impl ReadyOllama {
    #[cfg(test)]
    pub(in crate::native_generation) fn set_openai_direct_test_url(&mut self, url: String) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select OpenAI Chat Completions");
        };
        config.set_direct_test_url(url);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_openrouter_test_origin(&mut self, origin: &str) {
        self.set_openai_direct_test_url(format!("{origin}/api/v1/chat/completions"));
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_nanogpt_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select NanoGPT Chat Completions");
        };
        config.set_nanogpt_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_deepseek_test_origin(&mut self, origin: &str) {
        self.set_openai_direct_test_url(format!("{origin}/beta/chat/completions"));
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_deepinfra_test_origin(&mut self, origin: &str) {
        self.set_openai_direct_test_url(format!("{origin}/v1/openai/chat/completions"));
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_anthropic_test_url(&mut self, url: String) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Anthropic");
        };
        config.set_direct_test_url(url);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_anthropic_batch_test_timing(&mut self, wait_ms: u64, elapsed_ms: i64, cancel_timeout_ms: u64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Anthropic");
        };
        config.set_batch_test_timing(wait_ms, elapsed_ms);
        config.set_batch_cancel_timeout(cancel_timeout_ms);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_bedrock_test_origin(&mut self, origin: &str, now_ms: i64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Bedrock Claude");
        };
        config.set_bedrock_test_origin(origin, now_ms);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_gemini_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Gemini(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Gemini");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_vertex_test_origin(&mut self, origin: &str, now_ms: i64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Gemini(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Vertex");
        };
        assert!(config.is_vertex());
        config.set_test_origin(origin);
        config.set_test_time_ms(now_ms);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_google_count_test_origin(&mut self, origin: &str) {
        self.response.set_count_origin(url::Url::parse(origin).unwrap());
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_mistral_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Mistral(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Mistral");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn pin_template_clock(&mut self, now: f64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::TextTemplate(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select a text template");
        };
        config.clock = Box::new(ir::clock::Fixed(now));
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_horde_test_origin(&mut self, origin: &str) -> Arc<tokio::sync::Notify> {
        let ReadyConfig::Compatible { provider: CompatibleProvider::TextTemplate(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select a text template");
        };
        let waiting = Arc::new(tokio::sync::Notify::new());
        config.horde_loopback = Some(super::horde_transport::Loopback::new(origin, waiting.clone()));
        waiting
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_novelai_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::NovelAi(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select NovelAI");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_novellist_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select NovelList");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_legacy_instruct_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::LegacyInstruct(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select OpenAI legacy instruct");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_fallback_test_origin(&mut self, origin: &str) {
        for target in std::iter::once(&mut self.config).chain(self.fallbacks.remaining.iter_mut().map(|t| &mut t.config)) {
            match target {
                ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } =>
                    config.set_direct_test_url(format!("{origin}/v1/chat/completions")),
                ReadyConfig::Compatible { provider: CompatibleProvider::Cohere(config), .. } => config.set_test_origin(origin),
                ReadyConfig::Compatible { provider: CompatibleProvider::NovelAi(config), .. } => config.set_test_origin(origin),
                ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(config), .. } => config.set_test_origin(origin),
                ReadyConfig::Compatible { provider: CompatibleProvider::Echo(_) | CompatibleProvider::Unbuilt(_), .. } => {}
                _ => panic!("unexpected fallback test provider"),
            }
        }
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_cohere_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Cohere(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Cohere");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_streaming(&mut self) {
        let ReadyConfig::Ollama(config) = &mut self.config else { panic!("expected Ollama configuration"); };
        config.streaming = true;
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_cloud_test_origin(&mut self, origin: &str) {
        let config = match &mut self.config {
            ReadyConfig::Ollama(config) => config,
            ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } => return config.set_cloud_test_origin(origin),
            ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => return config.set_cloud_test_origin(origin),
            ReadyConfig::Compatible { .. } => panic!("expected an Ollama Cloud configuration"),
        };
        config.cloud.as_mut().expect("expected captured Cloud configuration").use_loopback(origin, None);
        config.host = origin.to_owned();
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_openai_config(&mut self, config: OpenAiConfig, messages: Vec<ir::chat::PromptMessage>) {
        self.set_buffered_config(CompatibleProvider::OpenAiCompatible(Box::new(config)), messages);
    }

    #[cfg(test)]
    pub(in crate::native_generation) fn set_buffered_config(&mut self, provider: CompatibleProvider, messages: Vec<PromptMessage>) {
        self.prepared.before_request = None;
        let before_request = self.response.has_before_request();
        self.config = ReadyConfig::Compatible { provider, messages, before_request, base_label: None, first_system: false };
    }
}
