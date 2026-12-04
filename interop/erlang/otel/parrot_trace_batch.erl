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

start_link(Config = #{receipt := R, exporter := Exporter}) ->
    otel_batch_processor:start_link(Config#{exporter => {?MODULE,{R,Exporter}}}).

on_start(Ctx, Span, Config) -> otel_batch_processor:on_start(Ctx, Span, Config).

on_end(Span = #span{trace_flags=Flags}, Config = #{receipt := R}) when ?IS_SAMPLED(Flags) ->
    atomics:add(R, ?OFFERED, 1),
    case otel_batch_processor:on_end(Span, Config) of
        true -> true;
        Refused -> atomics:add(R, ?REJECTED, 1), Refused
    end;
on_end(Span, Config) -> otel_batch_processor:on_end(Span, Config).

force_flush(Config) -> otel_batch_processor:force_flush(Config).

init({R, ExporterConfig}) ->
    case otel_exporter_traces:init(ExporterConfig) of
        {_,_} = Exporter -> {ok,{R,Exporter}};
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
