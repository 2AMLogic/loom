/**
 * @name Cleartext logging of sensitive information, excluding account ids
 * @description Logging sensitive information in plaintext can
 *              expose it to an attacker.
 * @kind path-problem
 * @problem.severity warning
 * @security-severity 7.5
 * @precision high
 * @id loom/rust-cleartext-logging
 * @tags security
 *       external/cwe/cwe-312
 *       external/cwe/cwe-359
 *       external/cwe/cwe-532
 */

/*
 * A copy of `rust/cleartext-logging` from `codeql/rust-queries`
 * (`queries/security/CWE-312/CleartextLogging.ql`), with one change in
 * `isSource`: a sensitive-data node counts as a source only if it has a
 * classification other than `id`.
 *
 * The `id` class (`codeql.concepts.internal.SensitiveDataHeuristics`:
 * `maybeAccountInfo`) is any name matching account, uid, user id or session id.
 * In this repository those are Forge account names, host ids and lease ids,
 * which the daemon logs by design, so they buried the `secret` and `password`
 * flows that matter (#17942). Those classes are kept, as are `certificate` and
 * `private`. The stock query is excluded in `../codeql-config.yml`.
 *
 * Re-diff against upstream when the pinned bundle changes the stock query.
 */

import rust
import codeql.rust.dataflow.DataFlow
import codeql.rust.dataflow.TaintTracking
import codeql.rust.security.CleartextLoggingExtensions
import codeql.rust.security.SensitiveData

/**
 * Sensitive data that is classified as something other than account
 * information.
 */
private class NonIdSensitiveData extends CleartextLogging::Source {
  NonIdSensitiveData() {
    exists(string c | c = this.(SensitiveData).getClassification() | c != "id")
  }
}

/**
 * A taint-tracking configuration for cleartext logging vulnerabilities.
 */
module CleartextLoggingConfig implements DataFlow::ConfigSig {
  import CleartextLogging

  predicate isSource(DataFlow::Node source) { source instanceof NonIdSensitiveData }

  predicate isSink(DataFlow::Node sink) { sink instanceof Sink }

  predicate isBarrier(DataFlow::Node barrier) { barrier instanceof Barrier }

  predicate isBarrierIn(DataFlow::Node node) {
    // make sources barriers so that we only report the closest instance
    isSource(node)
  }

  predicate isAdditionalFlowStep(DataFlow::Node node1, DataFlow::Node node2) {
    // flow from `a` to `&a`
    node2.asExpr().(RefExpr).getExpr() = node1.asExpr()
  }

  predicate allowImplicitRead(DataFlow::Node node, DataFlow::ContentSet c) {
    // flow out from tuple content at sinks.
    isSink(node) and
    c.getAReadContent() instanceof DataFlow::TuplePositionContent
  }

  predicate observeDiffInformedIncrementalMode() { any() }
}

module CleartextLoggingFlow = TaintTracking::Global<CleartextLoggingConfig>;

import CleartextLoggingFlow::PathGraph

from CleartextLoggingFlow::PathNode source, CleartextLoggingFlow::PathNode sink
where CleartextLoggingFlow::flowPath(source, sink)
select sink.getNode(), source, sink, "This operation writes $@ to a log file.", source,
  source.getNode().toString()
