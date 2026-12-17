use std::marker::PhantomData;
use std::sync::Arc;

use crate::context::Context;
use crate::fiber::{Cleanup, CordisError};
use crate::registry::{Inject, Plugin, ValidationError};
use crate::utils::{BoxError, BoxFuture, short_type_name};

pub trait Service: Sized + Send + Sync + 'static {
    type Config: Send + Sync + Clone + 'static;

    fn service_name() -> &'static str;

    fn plugin_name() -> &'static str {
        short_type_name::<Self>()
    }

    fn inject() -> Inject {
        Inject::default()
    }

    fn validate(_config: &Self::Config) -> Result<(), ValidationError> {
        Ok(())
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError>;

    fn init(self: Arc<Self>, _ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        Box::pin(async { Ok(()) })
    }

    fn plugin() -> ServicePlugin<Self> {
        ServicePlugin::new()
    }
}

pub struct ServicePlugin<S>(PhantomData<fn() -> S>);

impl<S> Default for ServicePlugin<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Clone for ServicePlugin<S> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}

impl<S> ServicePlugin<S> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<S: Service> Plugin for ServicePlugin<S> {
    type Config = S::Config;

    fn name(&self) -> Option<&str> {
        Some(S::plugin_name())
    }

    fn inject(&self) -> Inject {
        S::inject()
    }

    fn validate(&self, config: &Self::Config) -> Result<(), ValidationError> {
        S::validate(config)
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let instance = S::create(&ctx, config)?;
            ctx.provide(S::service_name(), Arc::clone(&instance))?;
            instance.init(&ctx).await?;
            Ok(None)
        })
    }
}
