import{a as e,r as t}from"./i18n-GB7OgHOC.js";import{B as n,L as r,P as i,V as a,m as o,w as s}from"./router-CQg_TZ8k.js";import{t as c}from"./live-CxJs6o1f.js";import{l,o as u}from"./page-C0ZteIui.js";import{t as d}from"./ident-Cr3Zf9ZL.js";import{i as f,o as p}from"./controls-Dh0t0CRE.js";import{i as m}from"./turn-DlRIuwYq.js";var h=[{value:`progress`,get label(){return e(`d2ee451`)}},{value:`result`,get label(){return e(`d36b1b0`)}}],g=[{value:`resume`,get label(){return e(`d2abac2`)}},{value:`fresh`,get label(){return e(`d964777`)}}],_=(e,t)=>e.find(e=>e.value===t)?.label??t;function v(e){if(e.kind===`cron`)return`cron ${e.spec}`;if(e.kind===`interval`){let t=Number(e.spec);return t%86400==0?`every ${t/86400}d`:t%3600==0?`every ${t/3600}h`:t%60==0?`every ${t/60}m`:`every ${t}s`}return e.kind===`once`?`at ${e.spec.slice(0,16)}`:e.spec}function y(e,t){let n=[...new Set([e.agent,...e.agent_options])].sort().map(e=>({alias:e,base:t?t(e):e})),r=new Map;for(let{base:e}of n)r.set(e,(r.get(e)??0)+1);return n.map(({alias:e,base:t})=>({value:e,label:(r.get(t)??0)>1&&t!==e?`${t} (${e})`:t}))}function b(n,a){let l=[];return n.enabled&&l.push(r`${t(`d6b88c5`)} <span class="tnum">${n.next_fire?o(n.next_fire):`—`}</span>`),l.push(r`${t(`d2b9bbc`)} <span class="tnum">${n.last_fired?o(n.last_fired):e(`da81b68`)}</span>`),l.push(_(h,n.output)),l.push(_(g,n.context)),a.agentLabel&&l.push(a.agentLabel),a.showChat&&n.chat_name&&l.push(n.chat_name),r`<div class="sched ${n.enabled?``:`is-off`}" id=${`s-${n.id}`}>
    <div class="sched-switch">
      ${p({checked:n.enabled,label:`${n.enabled?e(`d4e6fd0`):e(`ddced8a`)} ${n.human}`,disabled:!n.editable||a.busy,onChange:e=>a.onToggle(n,e)})}
    </div>
    <div class="sched-main">
      <div class="sched-title">
        <span class="sched-human">${n.human}</span>
        <span class="mono muted">#${n.id}</span>
        ${n.enabled?i:r`<span class="chip chip-quiet">${t(`d82395d`)}</span>`}
      </div>
      <p class="sched-prompt" title=${n.prompt}>${n.prompt}</p>
      <div class="sched-facts">${l.map((e,t)=>r`${t?r`<span class="meta-sep" aria-hidden="true"></span>`:i}<span>${e}</span>`)}</div>
      ${a.onRuns?x(n,a.runs,a.onRuns):i}
    </div>
    <div class="sched-actions">
      ${a.onSwitchAgent&&n.editable&&a.agentOptions?.some(e=>e.value!==n.agent)?r`<span class="select-wrap sched-agent-select">
            <select
              class="select"
              aria-label=${e(`d550006`,[n.id])}
              ?disabled=${a.busy}
              .value=${c(n.agent)}
              @change=${e=>{let t=e.target.value;t&&t!==n.agent&&a.onSwitchAgent?.(n,t)}}
            >
              ${a.agentOptions.map(e=>r`<option value=${e.value} ?selected=${e.value===n.agent}>${e.label}</option>`)}
            </select>
            ${s(`chevronDown`,`icon-sm`)}
          </span>`:i}
      <button class="btn btn-sm" aria-label=${e(`d4ff722`,[n.id])} ?disabled=${!n.editable||a.busy} @click=${()=>a.onEdit(n)}>
        ${s(`pencil`,`icon-sm`)}<span class="btn-label">${t(`d051836`)}</span>
      </button>
    </div>
  </div>`}function x(e,n,a){let o=i;return n?.open&&(n.loading?o=r`<p class="muted">${t(`d4927a5`)}</p>`:n.error?o=r`<p class="muted">${t(`de86014`,[n.error])}</p>`:n.turns?.length?o=r`${n.turns.map(e=>m(e))}`:n.turns&&(o=r`<p class="muted">${t(`de12d88`)}</p>`)),r`<details
    class="sched-runs"
    .open=${c(!!n?.open)}
    @toggle=${t=>{let r=t.target.open;r!==!!n?.open&&a(e,r)}}
  >
    <summary>${t(`d230c85`,[s(`chevronRight`,`icon-chev`)])}</summary>
    <div class="sched-runs-body">${o}</div>
  </details>`}async function S(t,n,r){try{let i=await t(`schedules.set_enabled`,{id:n.id,enabled:r});return u(e(r?`d47b29d`:`dbe6c8c`,[n.id]),`ok`),i}catch(t){return u(e(`d860480`,[a(t)]),`error`),null}}async function C(t,n,r,i){try{let a=await t(`schedules.edit`,{id:n.id,edit:{agent:r}});return u(e(`da80c77`,[n.id,i||r]),`ok`),a}catch(t){return u(e(`d7cf2e3`,[a(t)]),`error`),null}}function w(p,m,_){let b=v(m),x=y(m,_),S=m.agent_options.some(e=>e!==m.agent),C={agent:m.agent,when:b,prompt:m.prompt,output:m.output,context:m.context,check:null,checking:!1,saving:!1,error:``,errorKey:``},w,T=0;return l((l,_)=>{let v=()=>{w&&clearTimeout(w),w=setTimeout(async()=>{let e=++T;C.checking=!0,_.update();try{let t=await p(`schedules.check_when`,{when:C.when});e===T&&(C.check=t)}catch(t){e===T&&(C.check={ok:!1,next:[],error:a(t)})}e===T&&(C.checking=!1),_.update()},250)};!C.check&&!C.checking&&!w&&v();let y=async()=>{let t={};if(C.agent!==m.agent&&(t.agent=C.agent),C.when.trim()!==b&&(t.when=C.when.trim()),C.prompt!==m.prompt&&(t.prompt=C.prompt),C.output!==m.output&&(t.output=C.output),C.context!==m.context&&(t.context=C.context),!Object.keys(t).length)return l(m);C.saving=!0,C.error=``,_.update();try{let n=await p(`schedules.edit`,{id:m.id,edit:t});u(e(`deda078`,[m.id]),`ok`),l(n)}catch(e){C.error=a(e),C.errorKey=e instanceof n?e.key??``:``,C.saving=!1,_.update()}},E=C.check,D=E&&!E.ok;return r`<div class="dlg-head">
          <h2>${t(`d6d9314`)} <span class="mono muted">#${m.id}</span></h2>
          <p>${t(`d98b6b0`,[m.chat_name??m.chat_id,d(m.created_by,{agent:m.agent})])}</p>
        </div>
        <div class="dlg-body">
          <div class="form-grid">
            ${S?r`<label class="form-field">
                  <span class="form-label">${t(`dc1691e`)}</span>
                  <span class="select-wrap">
                    <select
                      class="select"
                      aria-label=${e(`dc1691e`)}
                      ?disabled=${C.saving}
                      .value=${c(C.agent)}
                      @change=${e=>{C.agent=e.target.value,_.update()}}
                    >
                      ${x.map(e=>r`<option value=${e.value} ?selected=${e.value===C.agent}>${e.label}</option>`)}
                    </select>
                    ${s(`chevronDown`)}
                  </span>
                </label>`:i}
            <label class="form-field">
              <span class="form-label">${t(`d42b1af`)}</span>
              <input
                class="field-input mono"
                type="text"
                spellcheck="false"
                autocomplete="off"
                .value=${c(C.when)}
                @input=${e=>{C.when=e.target.value,v()}}
              />
              ${C.checking&&!E?r`<span class="form-hint">${t(`d84717e`)}</span>`:E?.ok?r`<span class="form-hint">${E.human}${E.next.length?e(`dfc732b`):e(`dc967bb`)}</span>
                      ${E.next.length?r`<span class="next-fires">${E.next.map(e=>r`<span class="chip tnum">${o(e)}</span>`)}</span>`:i}`:D?r`<span class="form-hint err">${E.error}</span>${E.forms?r`<span class="form-hint mono">${E.forms}</span>`:i}`:i}
            </label>
            <label class="form-field">
              <span class="form-label">${t(`d4b47db`)}</span>
              <textarea
                class="field-input"
                rows="4"
                .value=${c(C.prompt)}
                @input=${e=>{C.prompt=e.target.value,_.update()}}
              ></textarea>
            </label>
            <div class="form-field">
              <span class="form-label">${t(`de32e26`)}</span>
              ${f({label:e(`de32e26`),value:C.output,options:h,onChange:e=>{C.output=e,_.update()}})}
            </div>
            <div class="form-field">
              <span class="form-label">${t(`d6fc38e`)}</span>
              ${f({label:e(`d6fc38e`),value:C.context,options:g,onChange:e=>{C.context=e,_.update()}})}
              <span class="form-hint">${t(`d31b731`)}</span>
            </div>
            ${C.error?r`<p class="row-error" role="alert">${s(`circleAlert`,`icon-sm`)}<span>${C.error}</span></p>`:i}
          </div>
        </div>
        <div class="dlg-foot">
          <button class="btn" @click=${()=>_.close()}>${t(`d2cd0f3`)}</button>
          <button class="btn btn-primary" ?disabled=${C.saving||!!D||!C.prompt.trim()} @click=${y}>
            ${C.saving?e(`dff509c`):e(`da3030b`)}
          </button>
        </div>`},{label:e(`dd6902b`,[m.id])})}export{S as a,C as i,y as n,b as r,w as t};