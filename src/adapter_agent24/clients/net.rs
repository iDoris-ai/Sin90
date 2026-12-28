//! The sandboxed module delegates HTTPS to the kernel. Keep SDK errors and
//! unsuccessful response bodies out of the public briefing error.
use std::future::Future;
use std::pin::Pin;

use agent24_os_sdk::{NetClient, NetMethod, NetRequest};

use crate::ai::briefing_feed::FeedClient;

impl FeedClient for NetClient {
    fn post_json(
        &self,
        url: &'static str,
        body: String,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async move {
            let request = NetRequest {
                url: url.to_owned(),
                method: NetMethod::Post,
                headers: [("content-type".to_owned(), "application/json".to_owned())].into(),
                body: Some(body),
            };
            let response = self
                .fetch(&request)
                .await
                .map_err(|_| "feed request failed".to_owned())?;
            if !(200..300).contains(&response.status) {
                return Err(format!("feed status {}", response.status));
            }
            Ok(response.body)
        })
    }
}
