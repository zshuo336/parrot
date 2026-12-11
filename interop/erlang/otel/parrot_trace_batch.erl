%% SPDX-License-Identifier: AGPL-3.0-only
-module(parrot_trace_batch).
-behaviour(otel_span_processor).
-behaviour(otel_exporter_traces).
-include_lib("opentelemetry/include/otel_span.hrl").
-include_lib("opentelemetry_api/include/opentelemetry.hrl").
-export([new_receipt/0, snapshot/1]).
-export([start_link/1, on_start/3, on_end/2, force_flush/1]).
-export([init/1, export/3, shutdown/1]).

-define(OFFERED, 1).
-define(REJECTED, 2).
-define(EXPORTED, 3).
-define(FAILED, 4).

new_receipt() -> atomics:new(4, [{signed,false}]).

%% Read completions before offers. During traffic a snapshot can conservatively
%% include work which has just finished. After quiescence the counts are exact.
snapshot(R) ->
    Rejected = atomics:get(R, ?REJECTED),
    Exported = atomics:get(R, ?EXPORTED),
    Failed = atomics:get(R, ?FAILED),
    Offered = atomics:get(R, ?OFFERED),
    #{offered => Offered, rejected => Rejected, exported => Exported,
      failed => Failed, unconfirmed => Offered - Rejected - Exported - Failed}.

start_link(Config) -> parrot_trace_queue:start_link(Config).
on_start(_Ctx, Span, _Config) -> Span.

on_end(Span = #span{trace_flags=Flags}, Config = #{receipt:=R}) when ?IS_SAMPLED(Flags) ->
    atomics:add(R, ?OFFERED, 1),
    case parrot_trace_queue:offer(Span, Config) of
        true -> true;
        false -> atomics:add(R, ?REJECTED, 1), dropped
    end;
on_end(#span{}, _) -> dropped;
on_end(_, _) -> {error,invalid_span}.

force_flush(Config) -> parrot_trace_queue:force_flush(Config).

%% Also usable as a counting exporter with an independently owned processor.
init({R,Config}) ->
    case otel_exporter_traces:init(Config) of
        {_,_}=Exporter -> {ok,{R,Exporter}};
        _ -> ignore
    end.

export(Table, Resource, {R,Exporter}) ->
    Size = ets:info(Table, size),
    try otel_exporter_traces:export(Exporter, Table, Resource) of
        Result ->
            Counter = case Result of
                ok -> ?EXPORTED;
                success -> ?EXPORTED;
                _ -> ?FAILED
            end,
            atomics:add(R, Counter, Size),
            Result
    catch Class:Reason:Stack ->
        atomics:add(R, ?FAILED, Size),
        erlang:raise(Class, Reason, Stack)
    end.

shutdown({_R,Exporter}) -> otel_exporter_traces:shutdown(Exporter).
