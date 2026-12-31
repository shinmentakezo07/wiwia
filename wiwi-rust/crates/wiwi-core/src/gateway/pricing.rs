//! Usage pricing and cache-savings accounting.

use super::*;

impl Gateway {
    /// Apply the shared cost/cache-savings/unpriced accounting for one usage
    /// block; `prompt`/`completion`/`cached`/`cache_creation` are the billed
    /// token counts.
    #[allow(clippy::too_many_arguments)]
    fn settle_pricing(
        &self,
        ctx: &mut RequestContext,
        dep: &Deployment,
        model_key: &str,
        prompt: i64,
        completion: i64,
        cached: i64,
        cache_creation: i64,
        includes_cached: bool,
    ) {
        let (state, savings) = {
            let cost = self.cost.read();
            let state = cost.cost_with_status(
                model_key,
                prompt,
                completion,
                cached,
                cache_creation,
                includes_cached,
                Some(&dep.provider.provider_type),
                Some(&dep.provider.name),
            );
            let savings = cost.cache_savings(
                model_key,
                Some(&dep.provider.provider_type),
                Some(&dep.provider.name),
                cached,
            );
            (state, savings)
        };
        ctx.cost = state.cost;
        ctx.cache_hit = cached > 0;
        ctx.metadata
            .insert("cache_savings".to_string(), json!(savings));
        if state.unpriced {
            tracing::warn!(
                model = %model_key,
                provider = %dep.provider.name,
                group = %dep.group,
                prompt_tokens = prompt,
                completion_tokens = completion,
                "unpriced_model"
            );
        }
    }

    /// Port of `_price`.
    pub(crate) fn price(&self, ctx: &mut RequestContext, dep: &Deployment, u: &ir::Usage) {
        let model_key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        ctx.usage = Some(u.clone());
        ctx.stream_usage = None;
        // Reconcile the admission-time tpm estimate (AUDIT #101).
        dep.settle_tokens(&ctx.request_id, u.prompt_tokens + u.completion_tokens);
        let includes_cached = u
            .cached_in_prompt
            .unwrap_or_else(|| prompt_includes_cached(dep));
        self.settle_pricing(
            ctx,
            dep,
            &model_key,
            u.prompt_tokens,
            u.completion_tokens,
            u.cached_tokens,
            u.cache_creation_tokens,
            includes_cached,
        );
    }

    /// Port of `_price_stream`.
    pub(crate) fn price_stream(
        &self,
        ctx: &mut RequestContext,
        dep: &Deployment,
        u: &dl::UsageFinal,
    ) {
        let model_key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        ctx.stream_usage = Some(u.clone());
        ctx.usage = Some(ir::Usage {
            prompt_tokens: u.prompt,
            completion_tokens: u.output,
            cached_tokens: u.cached,
            reasoning_tokens: u.reasoning,
            estimated: u.estimated,
            cache_creation_tokens: u.cache_creation,
            cached_in_prompt: u.cached_in_prompt,
        });
        dep.settle_tokens(&ctx.request_id, u.prompt + u.output);
        let includes_cached = u
            .cached_in_prompt
            .unwrap_or_else(|| prompt_includes_cached(dep));
        self.settle_pricing(
            ctx,
            dep,
            &model_key,
            u.prompt,
            u.output,
            u.cached,
            u.cache_creation,
            includes_cached,
        );
    }
}
