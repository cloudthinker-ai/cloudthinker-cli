const CYBER_VOCABULARY_PARAM: &str = "cyber_vocabulary";
const CYBER_VOCABULARY: &str = "2";
const CLI_VERSION_HEADER: &str = "x-cloudthinker-cli-version";
const CLI_COMMAND_HEADER: &str = "x-cloudthinker-cli-command";

fn speaks_cyber_vocabulary(path: &str) -> bool {
    path.split_once("/api/v1/")
        .is_some_and(|(_, rest)| matches!(rest.split('/').next(), Some("cyber" | "appsec")))
}

pub mod cli_trace {
    use std::sync::OnceLock;
    use std::time::Duration;

    pub struct Call<'a> {
        pub method: &'a str,
        pub route: &'static str,
        pub status: Option<u16>,
        pub elapsed: Duration,
        pub request_id: Option<&'a str>,
        pub error: Option<&'a reqwest::Error>,
    }

    pub struct Context {
        pub version: reqwest::header::HeaderValue,
        pub command: Option<reqwest::header::HeaderValue>,
        pub observe: fn(&Call<'_>),
    }

    static CONTEXT: OnceLock<Context> = OnceLock::new();

    pub fn install(context: Context) {
        CONTEXT.set(context).ok();
    }

    pub(crate) fn context() -> Option<&'static Context> {
        CONTEXT.get()
    }
}

impl ClientHooks<()> for Client {
    async fn pre<E>(
        &self,
        request: &mut reqwest::Request,
        _info: &OperationInfo,
    ) -> std::result::Result<(), Error<E>> {
        if speaks_cyber_vocabulary(request.url().path()) {
            request
                .url_mut()
                .query_pairs_mut()
                .append_pair(CYBER_VOCABULARY_PARAM, CYBER_VOCABULARY);
        }
        if let Some(context) = cli_trace::context() {
            let headers = request.headers_mut();
            headers.insert(CLI_VERSION_HEADER, context.version.clone());
            if let Some(command) = &context.command {
                headers.insert(CLI_COMMAND_HEADER, command.clone());
            }
        }
        Ok(())
    }

    async fn exec(
        &self,
        request: reqwest::Request,
        info: &OperationInfo,
    ) -> reqwest::Result<reqwest::Response> {
        let Some(context) = cli_trace::context() else {
            return self.client.execute(request).await;
        };
        let method = request.method().clone();
        let route = ROUTES
            .binary_search_by(|(name, _)| name.cmp(&info.operation_id))
            .ok()
            .and_then(|index| ROUTES.get(index))
            .map_or("/unknown", |(_, route)| *route);
        let started = std::time::Instant::now();
        let result = self.client.execute(request).await;
        let (status, request_id, error) = match &result {
            Ok(response) => (
                Some(response.status().as_u16()),
                response
                    .headers()
                    .get("x-request-id")
                    .and_then(|value| value.to_str().ok()),
                None,
            ),
            Err(error) => (error.status().map(|status| status.as_u16()), None, Some(error)),
        };
        (context.observe)(&cli_trace::Call {
            method: method.as_str(),
            route,
            status,
            elapsed: started.elapsed(),
            request_id,
            error,
        });
        result
    }
}
