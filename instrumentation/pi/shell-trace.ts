import {randomUUID} from 'node:crypto';

type Span = [start:number,end:number];
type Mark = {line:number; previousExitCode:number; spans:Span[]};

// Bash runs the original list in one process. The DEBUG trap reports only
// source line and status, before redirections and without expanding arguments.
export function shellTrace(source:string){
    if(!/[;\n&|]/.test(source)||/\b(?:BASH\w*|LINENO|FUNCNAME|SHELLOPTS|BASHOPTS|trap|exec|eval|source|set|shopt|export|readonly|declare|typeset|local|enable|unset)\b|(?:^|[;\n])\s*\.\s|\$(?:[-_]|\{[-_])|\/proc\/|\/dev\/fd\//.test(source))return;
    const token=randomUUID().replaceAll('-','');
    const start=`\x1e${token}:`,end='\x1f';
    const status=`__ascout_trace_${token}`;
    const marker=`trap 'for ${status} in "$?"; do builtin printf "${start}%s:%s${end}" "$LINENO" "$${status}"; builtin printf "${start}%s:%s${end}" "$LINENO" "$${status}" >&2; unset ${status}; done' DEBUG`;
    const streams={stdout:{pending:'',marks:[] as Mark[]},stderr:{pending:'',marks:[] as Mark[]}};
    let offset=0,unmarked=false;
    function feed(stream:keyof typeof streams,chunk:string,flush=false){
        const state=streams[stream];
        let pending=state.pending+chunk,output='';
        function append(text:string){
            if(!text)return;
            const end=offset+Buffer.byteLength(text);
            const mark=state.marks.at(-1),previous=mark?.spans.at(-1);
            if(!mark)unmarked=true;
            else if(previous?.[1]===offset)previous[1]=end;
            else mark.spans.push([offset,end]);
            offset=end;
            output+=text;
        }
        while(pending){
            const index=pending.indexOf(start);
            if(index<0){
                let hold=0;
                if(!flush){
                    const prefix=pending.lastIndexOf(start[0]);
                    if(prefix>=0&&start.startsWith(pending.slice(prefix)))hold=pending.length-prefix;
                }
                append(pending.slice(0,pending.length-hold));
                pending=pending.slice(pending.length-hold);
                break;
            }
            append(pending.slice(0,index));
            pending=pending.slice(index);
            const boundary=pending.indexOf(end,start.length);
            if(boundary<0){
                if(flush){append(pending);pending='';}
                break;
            }
            const match=/^(\d+):(\d+)$/.exec(pending.slice(start.length,boundary));
            if(match)state.marks.push({line:Number(match[1])-1,previousExitCode:Number(match[2]),spans:[]});
            else append(pending.slice(0,boundary+1));
            pending=pending.slice(boundary+1);
        }
        state.pending=pending;
        return output;
    }
    return {
        command:`${marker}\n${source}`,
        feed,
        finish(){
            const {stdout,stderr}=streams;
            if(unmarked||!stdout.marks.length||stdout.marks.length!==stderr.marks.length)return;
            if(!stdout.marks.every((mark,index)=>mark.line===stderr.marks[index].line
               &&mark.previousExitCode===stderr.marks[index].previousExitCode))return;
            return stdout.marks.map(({line,previousExitCode,spans},index)=>({line,previousExitCode,
                stdout:spans,stderr:stderr.marks[index].spans}));
        },
    };
}
