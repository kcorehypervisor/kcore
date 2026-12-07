//! Version-skew interceptor wrapper with warn-mode logging.

use kcore_api::{
    ClientIdentity, ClientMetadataInterceptor, EnforcementMode, ProductVersion, SkewDecision,
    VersionInterceptor, META_CLIENT_NAME, META_CLIENT_VERSION,
};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Request, Status};
use tracing::warn;

/// Stamp node-agent identity on calls to the controller.
pub fn stamp_controller(
    channel: Channel,
) -> InterceptedService<Channel, ClientMetadataInterceptor> {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .unwrap_or_else(|_| ProductVersion::new(0, 9, 1));
    InterceptedService::new(
        channel,
        ClientMetadataInterceptor::new(ClientIdentity::new("node-agent", version)),
    )
}

pub fn interceptor() -> impl FnMut(Request<()>) -> Result<Request<()>, Status> + Clone {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .unwrap_or_else(|_| ProductVersion::new(0, 9, 1));
    let inner = VersionInterceptor::new(version, EnforcementMode::CURRENT);
    move |request: Request<()>| {
        let decision = inner.evaluate(&request, "");
        if decision != SkewDecision::Ok {
            let name = request
                .metadata()
                .get(META_CLIENT_NAME)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-");
            let ver = request
                .metadata()
                .get(META_CLIENT_VERSION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-");
            warn!(
                client_name = %name,
                client_version = %ver,
                reason = decision.reason().unwrap_or("unknown"),
                message = %decision.message(),
                "API version skew (warn mode)"
            );
        }
        let mut ix = inner.clone();
        tonic::service::Interceptor::call(&mut ix, request)
    }
}
