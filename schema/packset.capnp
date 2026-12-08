@0xc3e1f4a29b7d6013;

# Cap'n Proto wire schema for packset HTTP negotiation and packset-embed IPC.

struct Hit {
  hasId @0 :Bool;
  id @1 :Text;
  text @2 :Text;
  score @3 :Float64;
  kind @4 :Text;
  hasTs @5 :Bool;
  ts @6 :Text;
  entities @7 :List(Text);
  hasBallots @8 :Bool;
  ballots @9 :UInt32;
  hasOf @10 :Bool;
  of @11 :UInt32;
  hasRerankScore @12 :Bool;
  rerankScore @13 :Float64;
  hasCosine @14 :Bool;
  cosine @15 :Float64;
  hasDenseRank @16 :Bool;
  denseRank @17 :UInt32;
  field @18 :Text;
  origin @19 :Text;
  hasDueAt @20 :Bool;
  dueAt @21 :Text;
  extraJson @22 :Text;
}

struct SearchResponse {
  hits @0 :List(Hit);
  extraJson @1 :Text;
}

struct AccessionsResponse {
  workspace @0 :Text;
  accessions @1 :List(Text);
}

struct HttpEnvelope {
  code @0 :UInt16;
  body :union {
    json @1 :Text;
    search @2 :SearchResponse;
    accessions @3 :AccessionsResponse;
    error @4 :Text;
  }
}

struct HttpRequestBody {
  json @0 :Text;
}

struct RerankQuery {
  question @0 :Text;
  candidates @1 :List(Text);
}

struct EmbedRequest {
  id @0 :Text;
  query @1 :Bool;
  payload :union {
    single @2 :Text;
    batch @3 :List(Text);
    rerank @4 :RerankQuery;
  }
}

struct DenseVector {
  values @0 :List(Float32);
}

struct SparseVector {
  indices @0 :List(UInt32);
  weights @1 :List(Float32);
}

struct LateResult {
  tokens @0 :List(DenseVector);
  pooled @1 :List(Float32);
  sparse @2 :SparseVector;
}

struct EmbedResponse {
  id @0 :Text;
  payload :union {
    vector @1 :List(Float32);
    vectors @2 :List(DenseVector);
    scores @3 :List(Float32);
    sparse @4 :SparseVector;
    late @5 :LateResult;
    error @6 :Text;
  }
}
