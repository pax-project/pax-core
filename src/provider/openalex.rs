use papers_openalex::{GetParams, ListParams, OpenAlexClient, OpenAlexError};

use super::{
    AppliedFilter, CandidateId, CandidateWork, DocType, FilterApplication, Filters, Provider,
    ProviderError, ProviderId, RawPage, SearchOptions, SearchPage, collect_pages,
};

/// OpenAlex serves at most 200 works per page.
const MAX_PAGE_SIZE: usize = 200;

/// Page-number paging stops at 10,000 results; going deeper needs cursor
/// paging, which offset-based [`collect_pages`] doesn't drive.
const MAX_RETRIEVABLE: u64 = 10_000;

pub struct OpenAlexProvider {
    client: OpenAlexClient,
}

impl OpenAlexProvider {
    pub fn new() -> Self {
        OpenAlexProvider {
            client: OpenAlexClient::new(),
        }
    }

    /// The works `work` cites — its reference list — paged, with
    /// `options.filters` applied server-side. `work` is anything
    /// [`Provider::get`] accepts: a `W…` id, or `doi:<doi>`.
    pub async fn references_page(
        &self,
        work: &str,
        options: &SearchOptions,
    ) -> Result<SearchPage, ProviderError> {
        let id = self.work_id(work).await?;
        let params = ListParams::builder()
            .filter(format!("cited_by:{id}"))
            .build();
        self.list_works_page(params, options).await
    }

    /// The works that cite `work`, paged, with `options.filters` applied
    /// server-side. `work` is as for [`Self::references_page`].
    pub async fn citations_page(
        &self,
        work: &str,
        options: &SearchOptions,
    ) -> Result<SearchPage, ProviderError> {
        let id = self.work_id(work).await?;
        let params = ListParams::builder().filter(format!("cites:{id}")).build();
        self.list_works_page(params, options).await
    }

    /// The works OpenAlex lists as related to `work` (its `related_works`,
    /// chosen algorithmically from shared concepts), paged, with
    /// `options.filters` applied server-side. `work` is as for
    /// [`Self::references_page`].
    ///
    /// The ids are fetched as works with one `openalex_id:` OR-filter, so the
    /// search filters apply as for any list. An OR-filter takes at most
    /// [`MAX_OR_VALUES`] values; a work lists far fewer related works (10 to
    /// 20), and any past that are left out. OpenAlex reports no total for
    /// the relation itself, so the page's `total` is `None`: a related list
    /// is never presented as complete.
    pub async fn related_page(
        &self,
        work: &str,
        options: &SearchOptions,
    ) -> Result<SearchPage, ProviderError> {
        let params = GetParams {
            select: Some("id,related_works".to_string()),
        };
        let found = self
            .client
            .get_work(work, &params)
            .await
            .map_err(work_error)?;
        let Some(filter) = related_filter(found.related_works.as_deref().unwrap_or_default())
        else {
            let applied = server_applied(&options.filters);
            return Ok(SearchPage::new(Vec::new(), None, None).with_filters(applied));
        };
        let params = ListParams::builder().filter(filter).build();
        let mut page = self.list_works_page(params, options).await?;
        page.total = None;
        Ok(page)
    }

    /// `work`'s `W…` id, looking it up when given another form (e.g. a DOI);
    /// [`ProviderError::NotFound`] when OpenAlex has no such work.
    async fn work_id(&self, work: &str) -> Result<String, ProviderError> {
        if is_work_id(work) {
            return Ok(work.to_string());
        }
        let found = self
            .client
            .get_work(work, &GetParams::default())
            .await
            .map_err(work_error)?;
        Ok(CandidateWork::from(found).id.native_id)
    }

    /// Pages through `list_works` for `params` (a search or filter with no
    /// paging set yet), adding `options.filters` to its `filter` expression.
    /// OpenAlex filters on every supported criterion server-side. No `select`
    /// is set, so every work comes with its abstract whatever
    /// [`SearchOptions::abstracts`] says.
    async fn list_works_page(
        &self,
        mut params: ListParams,
        options: &SearchOptions,
    ) -> Result<SearchPage, ProviderError> {
        let mut clauses: Vec<String> = params.filter.take().into_iter().collect();
        clauses.extend(filter_clauses(&options.filters));
        params.filter = (!clauses.is_empty()).then(|| clauses.join(","));

        let page = collect_pages(
            ProviderId::OpenAlex,
            options,
            MAX_PAGE_SIZE,
            Some(MAX_RETRIEVABLE),
            false,
            |offset, size| {
                let mut params = params.clone();
                params.per_page = Some(size as u32);
                params.page = Some((offset / size + 1) as u32);
                async move {
                    let response = self
                        .client
                        .list_works(&params)
                        .await
                        .map_err(|e| ProviderError::Request(e.to_string()))?;
                    let total = u64::try_from(response.meta.count).unwrap_or(0);
                    let works = response
                        .results
                        .into_iter()
                        .map(CandidateWork::from)
                        .collect();
                    Ok(RawPage::new(works, total))
                }
            },
        )
        .await?;
        Ok(page.with_filters(server_applied(&options.filters)))
    }
}

/// Every requested filter, applied server-side: OpenAlex filters on every
/// supported criterion.
fn server_applied(filters: &Filters) -> Vec<AppliedFilter> {
    filters
        .kinds()
        .into_iter()
        .map(|kind| AppliedFilter::new(kind, FilterApplication::Server))
        .collect()
}

/// The most values one OpenAlex OR-filter (`a|b|c`) takes.
const MAX_OR_VALUES: usize = 100;

/// The `openalex_id:` OR-filter selecting `related` (full work URIs, as
/// `related_works` gives them), at most [`MAX_OR_VALUES`] of them; `None`
/// when there are none.
fn related_filter(related: &[String]) -> Option<String> {
    let ids: Vec<&str> = related
        .iter()
        .map(|uri| uri.rsplit('/').next().unwrap_or(uri))
        .filter(|id| is_work_id(id))
        .take(MAX_OR_VALUES)
        .collect();
    (!ids.is_empty()).then(|| format!("openalex_id:{}", ids.join("|")))
}

/// Whether `id` is already an OpenAlex work id (`W` and digits), as opposed
/// to another form `get_work` resolves, like `doi:…`.
fn is_work_id(id: &str) -> bool {
    id.strip_prefix('W')
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
}

/// OpenAlex `filter` clauses for `filters`. A journal article and a
/// conference paper are both `type:article` in OpenAlex; the venue's source
/// type tells them apart.
fn filter_clauses(filters: &Filters) -> Vec<String> {
    let mut clauses = Vec::new();
    if let Some(years) = filters.years {
        if let Some(from) = years.from {
            clauses.push(format!("from_publication_date:{from}-01-01"));
        }
        if let Some(to) = years.to {
            clauses.push(format!("to_publication_date:{to}-12-31"));
        }
    }
    if let Some(doc_type) = filters.doc_type {
        clauses.push(
            match doc_type {
                DocType::JournalArticle => "type:article,primary_location.source.type:journal",
                DocType::ConferencePaper => "type:article,primary_location.source.type:conference",
                DocType::Preprint => "type:preprint",
                DocType::Review => "type:review",
                DocType::Book => "type:book",
                DocType::BookChapter => "type:book-chapter",
                DocType::Thesis => "type:dissertation",
                DocType::Dataset => "type:dataset",
            }
            .to_string(),
        );
    }
    if let Some(language) = &filters.language {
        clauses.push(format!("language:{language}"));
    }
    clauses
}

impl Default for OpenAlexProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Provider for OpenAlexProvider {
    fn id(&self) -> ProviderId {
        ProviderId::OpenAlex
    }

    async fn search(&self, query: &str) -> Result<Vec<CandidateWork>, ProviderError> {
        let page = self.search_page(query, &SearchOptions::default()).await?;
        Ok(page.works)
    }

    async fn get(&self, native_id: &str) -> Result<CandidateWork, ProviderError> {
        let work = self
            .client
            .get_work(native_id, &GetParams::default())
            .await
            .map_err(work_error)?;
        Ok(CandidateWork::from(work))
    }

    async fn search_by_author(&self, author: &str) -> Result<Vec<CandidateWork>, ProviderError> {
        let page = self
            .search_by_author_page(author, &SearchOptions::default())
            .await?;
        Ok(page.works)
    }

    async fn search_page(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<SearchPage, ProviderError> {
        let params = ListParams::builder().search(query.to_string()).build();
        self.list_works_page(params, options).await
    }

    async fn search_by_author_page(
        &self,
        author: &str,
        options: &SearchOptions,
    ) -> Result<SearchPage, ProviderError> {
        let params = ListParams::builder()
            .filter(format!("raw_author_name.search:{author}"))
            .build();
        self.list_works_page(params, options).await
    }

    async fn get_by_doi(&self, doi: &str) -> Result<CandidateWork, ProviderError> {
        // OpenAlex needs the `doi:` prefix — a bare DOI contains `/`, which
        // would otherwise be read as an extra path segment (`/works/10.1145/x`
        // looks like two segments, not one opaque id) and 404s.
        self.get(&format!("doi:{doi}")).await
    }
}

/// Maps an error fetching one work (by id or DOI): one OpenAlex doesn't
/// have is [`ProviderError::NotFound`].
fn work_error(e: OpenAlexError) -> ProviderError {
    match e {
        OpenAlexError::Api { status: 404, .. } => ProviderError::NotFound,
        e => ProviderError::Request(e.to_string()),
    }
}

impl From<papers_openalex::Work> for CandidateWork {
    fn from(value: papers_openalex::Work) -> Self {
        // `value.id` is a full URI, e.g. "https://openalex.org/W2741809807" —
        // keep just the trailing "W2741809807" as the native id, which is
        // also what `get_work` accepts.
        let native_id = value.id.rsplit('/').next().unwrap_or(&value.id).to_string();
        CandidateWork {
            id: CandidateId {
                provider: ProviderId::OpenAlex,
                native_id,
            },
            // Deep result pages include records missing any of these fields;
            // an empty value keeps the record visible instead of failing the search.
            title: value.title.unwrap_or_default(),
            authors: value
                .authorships
                .unwrap_or_default()
                .into_iter()
                .filter_map(|author| author.raw_author_name)
                .collect(),
            publish_date: value.publication_date.unwrap_or_default(),
            doi: value.doi,
            // Only a location's `pdf_url` is a PDF; `open_access.oa_url` is
            // often a repository landing page, which `fetch` would hash as
            // the paper. And only an open-access location's: a publisher's
            // (dl.acm.org/doi/pdf/…) needs a login and answers 403, so the
            // paper couldn't be fetched from it on any machine.
            pdf_url: value
                .best_oa_location
                .into_iter()
                .chain(value.locations.into_iter().flatten())
                .filter(|loc| loc.is_oa == Some(true))
                .find_map(|loc| loc.pdf_url),
            venue: value
                .primary_location
                .and_then(|loc| loc.source)
                .and_then(|source| source.display_name),
            abstract_text: value.abstract_text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_work_is_not_found() {
        let missing = work_error(OpenAlexError::Api {
            status: 404,
            message: "Not Found".to_string(),
        });
        assert!(matches!(missing, ProviderError::NotFound));
        let failed = work_error(OpenAlexError::Api {
            status: 500,
            message: "oops".to_string(),
        });
        assert!(matches!(failed, ProviderError::Request(_)));
    }

    #[test]
    fn work_missing_title_date_and_author_names_still_converts() {
        let work: papers_openalex::Work = serde_json::from_str(
            r#"{
                "id": "https://openalex.org/W1",
                "authorships": [{"author_position": "first"}]
            }"#,
        )
        .unwrap();
        let candidate = CandidateWork::from(work);
        assert_eq!(candidate.id.native_id, "W1");
        assert_eq!(candidate.title, "");
        assert_eq!(candidate.publish_date, "");
        assert!(candidate.authors.is_empty());
    }

    #[test]
    fn a_landing_page_as_the_only_open_access_url_is_no_pdf() {
        let work: papers_openalex::Work = serde_json::from_str(
            r#"{
                "id": "https://openalex.org/W2",
                "open_access": {
                    "is_oa": true,
                    "oa_url": "https://repositorio.unal.edu.co/handle/unal/81443"
                },
                "best_oa_location": {
                    "is_oa": true,
                    "landing_page_url": "https://repositorio.unal.edu.co/handle/unal/81443"
                },
                "locations": [{
                    "is_oa": true,
                    "landing_page_url": "https://repositorio.unal.edu.co/handle/unal/81443"
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(CandidateWork::from(work).pdf_url, None);
    }

    #[test]
    fn a_pdf_in_a_location_other_than_the_best_is_used() {
        let work: papers_openalex::Work = serde_json::from_str(
            r#"{
                "id": "https://openalex.org/W3",
                "open_access": {"is_oa": true, "oa_url": "https://hal.science/hal-1"},
                "best_oa_location": {
                    "is_oa": true,
                    "landing_page_url": "https://hal.science/hal-1"
                },
                "locations": [
                    {"is_oa": false, "landing_page_url": "https://doi.org/10.1/x"},
                    {"is_oa": true, "landing_page_url": "https://hal.science/hal-1"},
                    {"is_oa": true, "pdf_url": "https://arxiv.org/pdf/1703.06870"},
                    {"is_oa": true, "pdf_url": "https://example.org/later.pdf"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            CandidateWork::from(work).pdf_url.as_deref(),
            Some("https://arxiv.org/pdf/1703.06870")
        );
    }

    #[test]
    fn a_paywalled_publisher_pdf_is_no_pdf() {
        // OpenAlex lists the ACM Digital Library's PDF link on a closed
        // location; fetching it answers 403 without a login.
        let work: papers_openalex::Work = serde_json::from_str(
            r#"{
                "id": "https://openalex.org/W4",
                "open_access": {"is_oa": false},
                "locations": [{
                    "is_oa": false,
                    "landing_page_url": "https://doi.org/10.1145/224056.224075",
                    "pdf_url": "https://dl.acm.org/doi/pdf/10.1145/224056.224075"
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(CandidateWork::from(work).pdf_url, None);
    }

    #[test]
    fn a_listed_work_keeps_its_abstract() {
        // List requests set no `select`, so `abstract_inverted_index` comes
        // back in search and citation pages, not just `get`.
        let work: papers_openalex::Work = serde_json::from_str(
            r#"{
                "id": "https://openalex.org/W4",
                "abstract_inverted_index": {"Actors": [0], "send": [1], "messages.": [2]}
            }"#,
        )
        .unwrap();
        assert_eq!(
            CandidateWork::from(work).abstract_text.as_deref(),
            Some("Actors send messages.")
        );
        let params = ListParams::builder().search("actors".to_string()).build();
        assert!(params.select.is_none());
    }

    #[test]
    fn only_a_bare_w_id_skips_the_lookup() {
        assert!(is_work_id("W2741809807"));
        assert!(!is_work_id("doi:10.1145/359545.359563"));
        assert!(!is_work_id("W"));
        assert!(!is_work_id("https://openalex.org/W1"));
    }

    #[test]
    fn related_works_become_one_openalex_id_or_filter() {
        let work: papers_openalex::Work = serde_json::from_str(
            r#"{
                "id": "https://openalex.org/W2741809807",
                "related_works": [
                    "https://openalex.org/W2980172586",
                    "https://openalex.org/W2745347329",
                    "not a work id"
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            related_filter(&work.related_works.unwrap()).as_deref(),
            Some("openalex_id:W2980172586|W2745347329")
        );
        assert_eq!(related_filter(&[]), None);

        let many: Vec<String> = (0..150)
            .map(|i| format!("https://openalex.org/W{i}"))
            .collect();
        let filter = related_filter(&many).unwrap();
        assert_eq!(filter.matches('|').count(), MAX_OR_VALUES - 1);
    }

    #[test]
    fn filters_become_openalex_filter_clauses() {
        let filters = Filters::default()
            .with_years("2015-".parse().unwrap())
            .with_doc_type(DocType::ConferencePaper)
            .with_language("EN");
        assert_eq!(
            filter_clauses(&filters),
            [
                "from_publication_date:2015-01-01",
                "type:article,primary_location.source.type:conference",
                "language:en",
            ]
        );
        assert!(filter_clauses(&Filters::default()).is_empty());
    }
}
