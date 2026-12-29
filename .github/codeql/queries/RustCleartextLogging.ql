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
 * Portions copied from github/codeql (codeql-cli/v2.27.7), used under its license:
 *
 * MIT License
 *
 * Copyright (c) 2006-2025 GitHub, Inc.
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the "Software"), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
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
