%% SPDX-License-Identifier: AGPL-3.0-only
-module(causal_ack_exporter).
-behaviour(otel_exporter_traces).
-include_lib("opentelemetry/include/otel_span.hrl").
-export([init/1, export/3, shutdown/1]).

init(Port) -> {ok,Port}.
shutdown(_) -> ok.

export(Table, _Resource, Port) ->
    Spans = [{S#span.trace_id,S#span.span_id,S#span.parent_span_id}
             || S <- ets:tab2list(Table), S#span.end_time =/= undefined],
    case Spans of
        [] -> ok;
        _ ->
            {ok,Socket} = gen_tcp:connect({127,0,0,1},Port,[binary,{packet,4},{active,false}],3000),
            try
                ok = gen_tcp:send(Socket,term_to_binary(Spans)),
                case gen_tcp:recv(Socket,0) of
                    {ok,<<"ack">>} -> ok;
                    {ok,<<"refuse">>} -> failed_not_retryable;
                    {error,Reason} -> erlang:error({collector_connection,Reason})
                end
            after gen_tcp:close(Socket) end
    end.
