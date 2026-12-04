%% SPDX-License-Identifier: AGPL-3.0-only
-module(parrot_outbox).
-behaviour(gen_server).
-export([open/7, submit/4, status/1, wait_for_commit/3, close/1]).
-export([init/1, handle_call/3, handle_cast/2, handle_info/2, terminate/2]).

-define(MAX_BYTES, 16777216).
-define(MAX_CALLS, 64).
-record(box, {port,owner,trace_v1=false,reserved=#{},bytes=0,waiters=#{}}).

open(Executable,Directory,Source,Peer,Path,Session,TlsDir) ->
    try
        [Program|Args] = [argument(A) || A <- [Executable,Directory,Source,Peer,Path,Session,TlsDir]],
        gen_server:start(?MODULE,{self(),filename:absname(Program),Args},[])
    catch error:badarg -> {error,invalid} end.

argument(Value) ->
    case unicode:characters_to_list(Value) of
        [_|_]=Chars -> case lists:member(0,Chars) of true -> error(badarg); false -> Chars end;
        _ -> error(badarg)
    end.

submit(Box,Id,Key,Data) when is_binary(Id), is_binary(Key), is_binary(Data) ->
    Size = byte_size(Id)+byte_size(Key)+byte_size(Data),
    %% A standalone, uninstrumented sender can ship without the trace module.
    Parent = case code:is_loaded(parrot_trace) of false -> undefined; _ -> parrot_trace:current() end,
    case call(Box,{reserve,Size,is_binary(Parent)},infinity) of
        {ok,Ticket,true} -> call(Box,{submit,Ticket,Parent,Id,Key,Data},infinity);
        {ok,Ticket,false} -> call(Box,{submit,Ticket,<<>>,Id,Key,Data},infinity);
        Error -> Error
    end;
submit(_,_,_,_) -> {error,invalid}.

status(Box) -> call(Box,status,infinity).
wait_for_commit(Box,Seq,Timeout) when is_integer(Seq), Seq > 0, Seq =< 16#ffffffffffffffff,
                                      is_integer(Timeout), Timeout > 0, Timeout =< 16#ffffffff ->
    call(Box,{wait,Seq,erlang:monotonic_time(millisecond)+Timeout},Timeout);
wait_for_commit(_,_,_) -> {error,invalid}.
close(Box) ->
    case call(Box,close,infinity) of {error,closed} -> ok; Result -> Result end.

call(Box,Request,Timeout) ->
    try gen_server:call(Box,Request,Timeout)
    catch exit:{timeout,_} -> {error,timeout};
          exit:{_,{gen_server,call,_}} -> {error,closed}
    end.

init({Owner,Program,Args}) ->
    process_flag(trap_exit,true),
    Mon = monitor(process,Owner),
    %% An older executable ignores the opt-in and returns its original empty ready reply.
    Options = [binary,{packet,4},use_stdio,exit_status,{args,Args},
               {env,[{"PARROT_ERL_OUTBOX_CAPABILITIES","1"}]}],
    try open_port({spawn_executable,Program},Options) of
        Port ->
            case response(Port,0) of
                {ok,<<>>} -> {ok,#box{port=Port,owner=Mon}};
                {ok,<<Flags:64>>} -> {ok,#box{port=Port,owner=Mon,trace_v1=(Flags band 1 =/= 0)}};
                {error,Reason} -> {stop,Reason}
            end
    catch error:Why -> {stop,Why} end.

handle_call({reserve,BusinessBytes,HasParent},{Caller,_},S=#box{reserved=R,bytes=B,trace_v1=Supported})
  when is_integer(BusinessBytes), BusinessBytes >= 0, is_boolean(HasParent) ->
    Trace = Supported andalso HasParent,
    Size = BusinessBytes + case Trace of true -> 25; false -> 0 end,
    if Size+B > ?MAX_BYTES; map_size(R) >= ?MAX_CALLS -> {reply,{error,capacity},S};
       true ->
           Ticket = monitor(process,Caller),
           {reply,{ok,Ticket,Trace},S#box{reserved=R#{Ticket=>{Caller,Size}},bytes=B+Size}}
    end;
handle_call({submit,Ticket,Parent,Id,Key,Data},{Caller,_},S=#box{port=P,reserved=R}) ->
    Size = byte_size(Parent)+byte_size(Id)+byte_size(Key)+byte_size(Data),
    case maps:find(Ticket,R) of
        {ok,{Caller,Size}} ->
            S1 = release(Ticket,S),
            Tag = case Parent of <<>> -> 2; _ -> 5 end,
            Reply = case command(P,Tag,[Parent,<<(byte_size(Id)):32,(byte_size(Key)):32>>,Id,Key,Data]) of
                {ok,<<Seq:64>>} -> {ok,Seq};
                Error -> Error
            end,
            {reply,Reply,S1};
        _ -> {reply,{error,invalid},S}
    end;
handle_call(status,_,S) ->
    Reply = case command(S#box.port,1,[]) of
        {snapshot,Accepted,Ack,0} -> {ok,Accepted,Ack};
        {snapshot,_,_,Code} -> {error,reason(Code)};
        Error -> Error
    end,
    {reply,Reply,S};
handle_call({wait,Seq,Deadline},From={Caller,_},S=#box{waiters=W}) ->
    Result = command(S#box.port,1,[]),
    Remaining = Deadline-erlang:monotonic_time(millisecond),
    case Result of
        {snapshot,Accepted,_,_} when Seq > Accepted -> {reply,{error,invalid},S};
        {snapshot,_,Ack,_} when Seq =< Ack -> {reply,ok,S};
        {snapshot,_,_,Code} when Code =/= 0 -> {reply,{error,reason(Code)},S};
        {snapshot,_,_,_} when Remaining =< 0 -> {reply,{error,timeout},S};
        {snapshot,_,_,_} when map_size(W) >= ?MAX_CALLS -> {reply,{error,capacity},S};
        {snapshot,_,_,_} ->
            Mon = monitor(process,Caller),
            Timer = erlang:send_after(Remaining,self(),{expired,Mon}),
            {noreply,S#box{waiters=W#{Mon=>{Seq,From,Timer,Deadline}}}};
        Error -> {reply,Error,S}
    end;
handle_call(close,_,S) ->
    Reply = case command(S#box.port,3,[]) of {ok,<<>>} -> ok; Error -> Error end,
    {stop,normal,Reply,S}.

command(P,Tag,Data) ->
    try port_command(P,[<<Tag>>,Data]) of true -> response(P,Tag)
    catch error:badarg -> {error,closed} end.

response(P,Tag) ->
    receive
        {P,{data,<<1,Code:8/signed,Accepted:64,Ack:64>>}} when Tag =:= 1 ->
            {snapshot,Accepted,Ack,Code};
        {P,{data,<<Tag,0,Body/binary>>}} -> {ok,Body};
        {P,{data,<<Tag,Code:8/signed,_/binary>>}} -> {error,reason(Code)};
        {P,{exit_status,_}} -> self() ! {retire,P}, {error,closed};
        {'EXIT',P,_} -> self() ! {retire,P}, {error,closed}
    end.
reason(-1) -> invalid;
reason(-2) -> closed;
reason(-4) -> capacity;
reason(-5) -> rejected;
reason(-6) -> storage;
reason(_) -> runtime.

release(Mon,S=#box{reserved=R}) ->
    case maps:take(Mon,R) of
        error -> S;
        {{_,Size},Rest} ->
            demonitor(Mon,[flush]), S#box{reserved=Rest,bytes=S#box.bytes-Size}
    end.
finish(Mon,Result,S=#box{waiters=W}) ->
    case maps:take(Mon,W) of
        error -> S;
        {{_,From,Timer,Deadline},Rest} ->
            erlang:cancel_timer(Timer),
            demonitor(Mon,[flush]),
            Reply = case erlang:monotonic_time(millisecond) >= Deadline of
                true -> {error,timeout}; false -> Result end,
            gen_server:reply(From,Reply),
            S#box{waiters=Rest}
    end.

handle_cast(_,S) -> {noreply,S}.
handle_info({P,{data,<<4,Code:8/signed,Ack:64>>}},S=#box{port=P,waiters=W}) ->
    Next = maps:fold(fun(Mon,{Seq,_,_,_},Acc) ->
        if Seq =< Ack -> finish(Mon,ok,Acc);
           Code =/= 0 -> finish(Mon,{error,reason(Code)},Acc);
           true -> Acc end
    end,S,W),
    {noreply,Next};
handle_info({'DOWN',Mon,process,_,_},S=#box{owner=Mon}) ->
    {stop,normal,S};
handle_info({'DOWN',Mon,process,_,_},S) -> {noreply,finish(Mon,{error,closed},release(Mon,S))};
handle_info({expired,Mon},S) -> {noreply,finish(Mon,{error,timeout},S)};
handle_info({P,{exit_status,_}},S=#box{port=P}) -> {stop,normal,S};
handle_info({'EXIT',P,_},S=#box{port=P}) -> {stop,normal,S};
handle_info({retire,P},S=#box{port=P}) -> {stop,normal,S};
handle_info(_,S) -> {noreply,S}.
terminate(_,#box{port=P}) ->
    try port_close(P) catch error:badarg -> ok end,
    ok.
