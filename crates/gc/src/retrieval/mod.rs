//! The retrieval pipeline. Stage 2 parses a query into what ranks and what
//! filters; stage 3 reorders the candidates with a local cross-encoder; stage 4
//! gives each passage its parent, so a hit can come with its neighbours.

pub mod parents;
pub mod parse;
pub mod rerank;
pub mod synonyms;
