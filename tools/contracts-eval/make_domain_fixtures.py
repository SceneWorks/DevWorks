"""Structural coverage fixtures plus independent adversarial contract cases; no effects."""
from pathlib import Path
import copy,json,re
from domain_spec import TYPES,OPS,LEGACY_RESULTS,REVISIONS,ALIASES,alias_entry
ROOT=Path(__file__).resolve().parents[2];D=ROOT/'docs/architecture/contracts'
ALL=[c for n in ['fixtures','provider-package-fixtures','data-delivery-fixtures'] for c in json.loads((D/(n+'.json')).read_text())]
def valid(entry):return json.loads(next(c['raw'] for c in ALL if c['entry']==entry and c['typedValid']))
ART={'artifactId':'artifact-a','versionId':'version-a','sha256':'a'*64,'byteLength':'8','mediaType':'text/plain'}
STAMP={'storeId':'store-a','restoreEpoch':'0','sequence':'1','policyRevision':'1','scopeRevision':'1'}
BASE={'Id':'id-a','Revision':'1','Counter':'0','ProjectId':'project-a','RootId':'root-a','ActorId':'actor-a','AssignmentId':'assignment-a','OperationId':'operation-a','QueryId':'query-a','RequestKey':'request-a','CommandId':'command-a','EventId':'event-a','StoreId':'store-a','ResourceId':'resource-a','CorrelationId':'correlation-a',
 'Label':'fixture','Text':'fixture','DefaultValueText':'fixture','GraphUnitKey':'src/main.rs','GraphText':'fixture source','Content':'Fixture content','Cursor':'cursor-a','RelativePath':'src/main.rs','Url':'https://fixture.invalid/path','Money':'0','SignedCounter':'-1','PositiveCounter':'1','Finite':0.5,'Probability':0.5,'bool':False,'i32':1,'Limit':20,'Depth':2,'Port':8765,'ByteLimit':4096,'TokenBudget':1500,'ArtifactTags':['evidence'],'PathSet':['src/lib.rs'],'DynamicJson':{'input':'fixture'},'SavedCommandInput':{'input':'fixture'},
 'DataScope':{'kind':'Workspace'},'ViewSelection':{'kind':'Published','repositoryIds':['repo-a']},'Coverage':{'state':'Complete','gaps':[],'moreGaps':False},'Digest':'a'*64,'ArtifactRef':ART,'SchemaRef':{'schemaId':'fixture/object','revision':'1','sha256':'a'*64},'Attribution':{'kind':'Workspace','sessionId':'session-a'},'GitOid':{'format':'Sha1','hex':'a'*40},'ReadStamp':STAMP,'OperationState':'ObservedComplete',
 'RootControl':{'rootId':'root-a','revision':'1','desiredState':'Enabled'},'Blockers':{'items':[],'hasMore':False},'EligibilityTarget':{'kind':'root','id':'root-a'},'Purpose':'Planning',
 'DeliveryBarrier':valid('delivery-barrier'),'DeliverySnapshot':valid('delivery-snapshot'),'GraphPage':valid('graph-page'),'RetrievalPage':valid('retrieval-page'),'TranscriptPage':valid('transcript-page'),'Event':valid('event'),
 'Citation':{'source':{'kind':'Managed','version':ART,'extractionRevision':'1'},'blockId':'block-a','contentDigest':'b'*64,'locator':{'kind':'Text','firstLine':1,'lastLine':1}}}
def camel(s):return re.sub(r'_([a-z])',lambda m:m[1].upper(),s)
def sample(t):
 if t.startswith('?'):return None
 if t in BASE:return copy.deepcopy(BASE[t])
 if '<' in t:
  outer,inner=t.split('<',1);inner=inner[:-1]
  if outer in ['Page','HistoryPage']:return {'items':[],'hasMore':False}
  return [sample(inner)] if outer in ['NonEmpty','PlanFeatures'] else []
 d=TYPES[t]
 if d['kind']=='versioned':return sample(d['legacy'])
 if d['kind']=='enum':return d['values'][0]
 if d['kind']=='union':
  k,fs=next(iter(d['variants'].items()));v={'kind':k,**{camel(n):sample(f) for n,f in fs.items() if not f.startswith('?')}}
 else:v={camel(n):sample(f) for n,f in d['fields'].items() if not f.startswith('?')}
 if t in ['ClaimDraft','KnowledgeClaim']:v['value']='A retained fact'
 if t=='KnowledgeBatch':v['claims']=[sample('ClaimDraft')]
 if t=='EnvironmentEntry':v['value']='fixture'
 if t=='EvalReport':v['outcome']='not_applicable'
 if t=='UsageReportRange':v['endMs']='1'
 if t=='UsageQueryContext':v['interval']='day'
 if t=='UsageAggregatePage':v['context']['reportKind']='AssistantUsage'
 if t=='UsageFilterOptions':v['context']['reportKind']='Filters'
 if t=='UsageCostSnapshot':v.update(priceKind='Untracked',priceOrigin='Untracked',untrackedReason='No known tariff',monetaryComplete=False)
 if t=='DecisionQuestion':v['criteria']=[{'name':'yes'},{'name':'no'}]
 if t=='UsageItem':v['amountUsd']='0'
 if t=='ArtifactReadContent':v.update(content='fixture',nextByte='7',truncated=True)
 if t=='HelpSnapshot':v['canGenerate']=True
 if t=='HelpCapabilityMetadata':v['available']=True
 if t=='ProcessOutput':v['nextByte']=str(len(v['content'].encode()))
 if t=='EmbeddingSpacePage':v['availabilityReason']='Qualification is unavailable in this recorded fixture'
 if t=='ConventionRecord':v['content']=copy.deepcopy(ART)
 if t=='ConventionRetrieval':v['reason']='No compatible embedding space is selected'
 if t=='ConventionReadView':v['passage']=sample('ConventionPassage')
 if t=='ConventionMutation':v['convention']=sample('ConventionRecord')
 return v

def request(name,mode):
 d=OPS[name];fs=d[mode.lower()+'Fields'] if d['mode']=='Hybrid' else d['fields']
 body={'kind':name,**{camel(n):sample(t) for n,t in fs.items() if not t.startswith('?')}}
 if d.get('exactlyOne'):m=d['exactlyOne'][0];body[camel(m)]=sample(fs[m][1:])
 if d.get('inputAlternatives'):
  for n in d['inputAlternatives'][0]['members']:body[camel(n)]=sample(fs[n][1:])
 if name=='git.diff':body['paths']=['src/name:part\\literal.rs']
 if name=='tasks.create':body['parentId']='feature-a'
 if name=='tasks.assign':body['clearAssignment']=True
 if name=='tasks.set_feature':body['clearFeature']=True
 if name=='projects.purge':body['confirm']=True
 if name=='workflows.reassign_and_remove':body['destinationStatusId']='status-other'
 if name in ['knowledge.entity_bundle','knowledge.entity_graph','knowledge.expand_frontier']:body['query']['entityIds']=['entity-a']
 if name=='knowledge.claim_bundle':body['query']['claimIds']=['claim-a']
 if name=='queue.reconcile':body['resolution']='Reconcile'
 if name.startswith('maintenance.prune_'):body['previewOnly']=True
 if name=='watch.create':body['process']=sample('ProcessSpec')
 frame={'mode':mode,'protocol':'1.0-draft.1',('queryId' if mode=='Query' else 'requestKey'):'request-a','body':body}
 if d.get('introducedRevision',1)>1:frame['schemaRevision']=d['introducedRevision']
 return frame

def result(name,t):
 value=sample(t)
 if t=='PrunePreview':
  value['kind']={'maintenance.prune_diagnostics':'Diagnostics','maintenance.prune_index_runs':'IndexRuns',
    'maintenance.prune_messages':'Messages','maintenance.prune_sessions':'Sessions'}[name]
 if t=='GraphPage':
  if name in ['code.source','code.snippet']:value['result']={'kind':'Source','citation':copy.deepcopy(BASE['GraphPage']['result']['nodes'][0]['citation']),'text':'fixture source'}
  elif name=='code.graph_schema':value['result']={'kind':'Schema','schema':copy.deepcopy(ART)}
  elif name=='code.graph_scope_status':value['result']={'kind':'ScopeStatus','coverage':sample('Coverage')}
  else:value['result']={'kind':'Nodes','nodes':[]}
 if t=='WorkRecord':
  value['kind']={'tasks':'Task','issues':'Issue'}.get(name.split('.')[0],'Feature')
  if value['kind']=='Task':value['parentId']='feature-a'
 return {'kind':name,'value':value}

CASES=[]; POS={}
def case(id,entry,value,typed=True,schema=True):
 CASES.append({'id':id,'entry':entry,'raw':json.dumps(value,separators=(',',':')),'typedValid':typed,'schemaValid':schema})
 if typed:POS[id]=copy.deepcopy(value)
for name,d in OPS.items():
 for mode in ([d['mode']] if d['mode']!='Hybrid' else ['Query','Command']):case('input-'+name+'-'+mode,'domain-request'+('.r'+str(d['introducedRevision'])if d.get('introducedRevision',1)>1 else ''),request(name,mode))
for name,t in ({n:d['result'] for n,d in OPS.items()}|LEGACY_RESULTS).items():
 case('result-'+name,'operation-result'+('.r'+str(OPS[name]['introducedRevision'])if OPS.get(name,{}).get('introducedRevision',1)>1 else ''),result(name,t))
# DW-37 uses successor revisions, preserving the published revision-1 and revision-2 schemas.
_db_read=copy.deepcopy(POS['input-database.read-Query'])
_db_read.update(schemaRevision=9)
_db_read['body'].update(scope={'kind':'Project','projectId':'project-a'},statement='SELECT 1',
 includeSchemaDigest=True,schemaPreview='ALTER TABLE contacts ADD label TEXT')
case('input-database.read-scoped-schema-preview','domain-request.r9',_db_read)
_db_legacy=copy.deepcopy(_db_read)
_db_legacy.pop('schemaRevision')
case('reject-database.read-revision-one-preview','domain-request',_db_legacy,False,False)
_db_write=copy.deepcopy(POS['input-database.execute_write-Command'])
_db_write.update(schemaRevision=9)
_db_write['body'].update(scope={'kind':'Project','projectId':'project-a'},
 statement='UPDATE fixture SET label = :label',parameters=[{'name':'label','value':{'kind':'Text','value':'fixture'}}])
case('input-database.execute_write-scoped','domain-request.r9',_db_write)
_db_direct=copy.deepcopy(POS['input-database.direct_schema_change-Command'])
_db_direct.update(schemaRevision=9)
_db_direct['body'].update(expectedSchemaDigest='a'*64,fallbackReason='Approved emergency repair')
case('input-database.direct_schema_change-exact-fallback','domain-request.r9',_db_direct)
_db_migration=copy.deepcopy(POS['input-database.apply_migration-Command'])
_db_migration.update(schemaRevision=9)
_db_migration['body']['source']={'repositoryId':'repo-a','commit':{'format':'Sha1','hex':'a'*40},
 'path':'migrations/001.sql'}
case('input-database.apply_migration-git-source','domain-request.r9',_db_migration)
_db_read_result=result('database.read','DbReadResult')
_db_read_result['value']['schemaDigest']='a'*64
case('result-database.read-with-schema-digest','operation-result.r9',_db_read_result)
case('reject-database.read-result-before-schema-digest','operation-result.r2',_db_read_result,False,False)
for _name in ['database.execute_write','database.direct_schema_change','database.apply_migration']:
 case('r9-result-'+_name,'operation-result.r9',result(_name,'DbWriteResult'))
_mysql=copy.deepcopy(POS['input-database.mysql_readonly_query-Query'])
_mysql['body'].update(source='fixture',sql='SELECT 1 AS item',limit=1)
case('input-database.mysql_readonly_query-current','domain-request.r9',{**_mysql,'schemaRevision':10})
case('reject-database.mysql_readonly_query-before-introduction','domain-request.r2',
 {**_mysql,'schemaRevision':2},False,False)
_mysql_value={'kind':'database.mysql_readonly_query','value':{
 'rows':[{'payload':'AQI='}],'rowCount':1}}
case('result-database.mysql_readonly_query-retained-binary','operation-result.r9',_mysql_value)
_mysql_current=copy.deepcopy(_mysql_value)
_mysql_current['value'].update(rows=[{'payload':ART}],columns=[{'name':'payload','dataType':'blob','sensitive':False}],truncated=True)
case('result-database.mysql_readonly_query-current-binary','operation-result.r10',_mysql_current)
case('reject-database.mysql_readonly_query-current-before-revision','operation-result.r9',
 _mysql_current,False,False)
# Watcher sources (DW-96): exactly one of a process, a probe and a timer; only a probe takes a
# maximum lifetime, a timer keeps no output tail, and a probe runs at most once a second.
_watch=request('watch.create','Command')
_proc=_watch['body']['process']
def _watch_body(**members):
 frame=copy.deepcopy(_watch); frame['body']={'kind':'watch.create',**members}; return frame
_probe={'process':_proc,'intervalMs':'1000','condition':{'exitCode':0,'outputPattern':'ready'}}
case('input-watch.create-probe','domain-request.r8',_watch_body(probe=_probe,maxLifetimeMs='60000',tailBytes=64))
case('input-watch.create-timer-after','domain-request.r8',_watch_body(timer={'afterMs':'5000'}))
case('input-watch.create-timer-at','domain-request.r8',_watch_body(timer={'atMs':'1700000000000'}))
def _assignment_watch(revision, **members):
 frame=_watch_body(assignmentId='child-a',**members); frame['schemaRevision']=revision; return frame
case('input-watch.create-assignment','domain-request.r18',_assignment_watch(18))
case('reject-watch.create-assignment-legacy','domain-request.r9',_assignment_watch(9),False,False)
case('reject-watch.create-assignment-and-process','domain-request.r18',_assignment_watch(18,process=_proc),False,True)
case('reject-watch.create-assignment-output','domain-request.r18',_assignment_watch(18,tailBytes=64),False,True)
case('reject-watch.create-two-sources','domain-request.r8',_watch_body(process=_proc,timer={'afterMs':'5000'}),False,True)
case('reject-watch.create-no-source','domain-request.r8',_watch_body(),False,True)
case('reject-watch.create-process-lifetime','domain-request.r8',_watch_body(process=_proc,maxLifetimeMs='60000'),False,True)
case('reject-watch.create-timer-tail','domain-request.r8',_watch_body(timer={'afterMs':'5000'},tailBytes=64),False,True)
case('reject-watch.create-probe-too-often','domain-request.r8',_watch_body(probe={**_probe,'intervalMs':'999'}),False,True)
# Published ports (DW-189): bind loopback unless a port sets exposeBeyondLoopback (revision 8).
_create=request('containers.create','Command')
_port={'containerPort':80,'hostPort':8080,'protocol':'Tcp'}
def _create_body(**port):
 frame=copy.deepcopy(_create); frame['schemaRevision']=8; frame['body']['spec']['ports']=[{**_port,**port}]; return frame
case('input-containers.create-wider-bind','domain-request.r8',_create_body(exposeBeyondLoopback=True))
case('input-containers.create-loopback-bind','domain-request.r8',_create_body())
case('reject-containers.create-wider-bind-not-bool','domain-request.r8',_create_body(exposeBeyondLoopback='yes'),False,False)
# Dependency installs (DW-302): lifecycle scripts stay disabled unless allowScripts (revision 8).
def _install_body(**fields):
 frame=request('process.install_project_dependencies','Command'); frame['schemaRevision']=8; frame['body'].update(fields); return frame
case('input-process.install_project_dependencies-allow-scripts','domain-request.r8',_install_body(allowScripts=True))
case('input-process.install_project_dependencies-no-scripts','domain-request.r8',_install_body(allowScripts=False))
case('reject-process.install_project_dependencies-allow-scripts-not-bool','domain-request.r8',_install_body(allowScripts='yes'),False,False)
case('reject-watch.create-timer-both-times','domain-request.r8',_watch_body(timer={'afterMs':'5000','atMs':'1'}),False,False)
# Matches (DW-95): a regex over a launched process's output or a file; a file watcher needs one.
_file={'path':_proc['workingDirectory']}
_match={'pattern':'ready','each':True,'minIntervalMs':'1000'}
case('input-watch.create-process-match','domain-request.r8',_watch_body(process=_proc,matching={'pattern':'ready','each':False}))
case('input-watch.create-file-match','domain-request.r8',_watch_body(file=_file,matching=_match,maxLifetimeMs='60000'))
case('reject-watch.create-file-without-match','domain-request.r8',_watch_body(file=_file),False,True)
case('reject-watch.create-timer-match','domain-request.r8',_watch_body(timer={'afterMs':'5000'},matching=_match),False,True)
case('reject-watch.create-match-too-often','domain-request.r8',_watch_body(process=_proc,matching={**_match,'minIntervalMs':'99'}),False,True)
_github_run={'repositoryId':'github-repository','workflowRunId':'45402362601'}
_github_pr={'repositoryId':'github-repository','pullRequestNumber':'263'}
def _github_watch(target,revision=9,**extra):
 frame=_watch_body(github=target,**extra); frame['schemaRevision']=revision; return frame
case('input-watch.create-github-run','domain-request.r9',_github_watch(_github_run,maxLifetimeMs='60000'))
case('input-watch.create-github-pr','domain-request.r9',_github_watch(_github_pr))
case('reject-watch.create-github-r8','domain-request.r8',_github_watch(_github_run,revision=8),False,False)
case('reject-watch.create-github-two-targets','domain-request.r9',_github_watch({**_github_run,**_github_pr}),False,False)
case('reject-watch.create-github-zero','domain-request.r9',_github_watch({**_github_run,'workflowRunId':'0'}),False,True)
case('reject-watch.create-github-tail','domain-request.r9',_github_watch(_github_run,tailBytes=64),False,True)
_github_watcher=result('watch.inspect','WatcherRecord')
_github_watcher['value']['sourceKind']='GitHub'
_github_watcher['value']['github']=_github_run
case('result-watch.inspect-github','operation-result.r9',_github_watcher)
for op in ('watch.list','watch.inspect','watch.cancel'):
 for revision in (9,18):
  frame=request(op,OPS[op]['mode']); frame['schemaRevision']=revision
  case(f'input-{op}-r{revision}',f'domain-request.r{revision}',frame)
# Stable handwritten assertions cover wrong mode, authority/provenance injection,
# dangerous ambiguity, partial/unknown effects and cross-operation substitution.
def mutate(id,base,path,value,typed=False,schema=False,entry=None):
 obj=copy.deepcopy(POS[base]);cur=obj
 for k in path[:-1]:cur=cur[k]
 if value is DELETE:cur.pop(path[-1],None)
 else:cur[path[-1]]=value
 case(id,entry or next(c['entry'] for c in CASES if c['id']==base),obj,typed,schema)
DELETE=object()
# Eval contracts retain explicit outcome denominators and reject misleading proxy claims.
mutate('reject-eval-query-mode','input-evals.grade-Command',['mode'],'Query')
mutate('reject-eval-forged-activation','input-evals.grade-Command',['body','suite','active'],True)
mutate('reject-eval-empty-suite','input-evals.grade-Command',['body','suite','checks'],[])
mutate('reject-eval-suite-byte-budget','input-evals.grade-Command',['body','suite','checks'],[{'id':'check-'+str(i),'ruleRef':'r'*4096,'measurement':'Proxy','predicate':{'kind':'ToolSucceeded','operation':'native/git.commit'}} for i in range(17)],typed=False,schema=True)
mutate('reject-eval-unknown-outcome','result-evals.grade',['value','outcome'],'success')
mutate('reject-eval-coverage-disagreement','result-evals.grade',['value','coverage','eligible'],'1',typed=False,schema=True)
mutate('reject-eval-rate-without-denominator','result-evals.grade',['value','coverage','passRate'],1.0,typed=False,schema=True)
mutate('eval-text-proxy-predicate','input-evals.grade-Command',['body','suite','checks',0,'predicate'],{'kind':'TranscriptContains','entryKind':'UserMessage','text':'hello'},typed=True,schema=True)
mutate('reject-eval-false-enforced-rule','input-evals.grade-Command',['body','suite','checks',0,'measurement'],'EnforcedRule',typed=False,schema=True)
mutate('eval-valid-text-proxy','input-evals.grade-Command',['body','suite','checks',0],{'id':'check-a','ruleRef':'RULE-1','measurement':'Proxy','predicate':{'kind':'TranscriptContains','entryKind':'UserMessage','text':'hello'}},typed=True,schema=True)

# Exact local task reviews use no PR identity. Candidate evidence uses its original final review
# plus a complete classified diff, and is a separate selected write within the request operation.
_review_root={'rootId':'feature-a','expectedRevision':'2','policyRevision':'3'}
_review_base={'format':'Sha1','hex':'a'*40}
_review_head={'format':'Sha1','hex':'b'*40}
_local_review={'taskId':'task-a','diffs':[
 {'repositoryId':'repo-a','worktreeId':'tree-a','base':_review_base,'head':_review_head}
]}
_review_repair={'originalReviewId':'review-a','expectedReviewRevision':'4','repositoryId':'repo-a',
 'reviewedHead':_review_base,'candidateHead':_review_head,
 'diagnoses':[{'failedCheckId':'failed-a','diagnosis':'Repair the failing CI environment'}],
 'changes':[{'changeDigest':'a'*64,'reason':{'kind':'RequiredCheck','failedCheckId':'failed-a'}}],
 'focusedCheckIds':['focused-a'],'verificationReport':copy.deepcopy(ART)}
def _review_request(revision=15, **members):
 return {'mode':'Command','protocol':'1.0-draft.1','schemaRevision':revision,
  'requestKey':'review-request','body':{'kind':'reviews.request',**_review_root,**members}}
case('input-reviews.request-local','domain-request.r15',_review_request(localTarget=_local_review))
case('input-reviews.request-candidate','domain-request.r15',_review_request(candidateRepair=_review_repair))
case('reject-reviews.request-local-legacy','domain-request',_review_request(revision=1,localTarget=_local_review),False,False)
case('reject-reviews.request-two-targets','domain-request.r15',_review_request(localTarget=_local_review,candidateRepair=_review_repair),False,False)
case('reject-reviews.request-duplicate-local-repo','domain-request.r15',
     _review_request(localTarget={**_local_review,'diffs':_local_review['diffs']*2}),False,True)
case('input-reviews.readiness-local','domain-request.r15',{'mode':'Query','protocol':'1.0-draft.1',
 'schemaRevision':15,'queryId':'review-query','body':{'kind':'reviews.readiness','rootId':'feature-a',
 'policyRevision':'3','localTarget':_local_review}})
for name in ('list','inspect','findings','respond','adjudicate'):
 op='reviews.'+name
 frame=request(op,OPS[op]['mode'])
 frame['schemaRevision']=15
 case('input-'+op+'-r15','domain-request.r15',frame)



for source in TYPES['EvalRecordSource']['values']:
 mutate('eval-record-field-'+source,'input-evals.grade-Command',['body','suite','checks',0,'predicate'],{'kind':'RecordFieldEquals','source':source,'pointer':'/state','expected':{'observed':True}},typed=True,schema=True)
mutate('reject-eval-unknown-record-source','input-evals.grade-Command',['body','suite','checks',0,'predicate'],{'kind':'RecordFieldEquals','source':'ArbitrarySql','pointer':'/state','expected':'value'})
mutate('eval-invalid-record-pointer-is-runtime-grader-error','input-evals.grade-Command',['body','suite','checks',0,'predicate'],{'kind':'RecordFieldEquals','source':'WorkState','pointer':'/bad~2escape','expected':None},typed=True,schema=True)
mutate('eval-escaped-record-pointer','input-evals.grade-Command',['body','suite','checks',0,'predicate'],{'kind':'RecordFieldEquals','source':'Session','pointer':'/a~1b/~0key','expected':[True,1,'value']},typed=True,schema=True)

for outcome in TYPES['EvalOutcome']['values']:
 coverage={'eligible':'1','graded':'1' if outcome in ['passed','failed'] else '0',
   'ungraded':'0' if outcome in ['passed','failed'] else '1','passed':'1' if outcome=='passed' else '0',
   'failed':'1' if outcome=='failed' else '0','ungradedReasons':[] if outcome in ['passed','failed'] else [{'outcome':outcome,'count':'1'}]}
 if outcome in ['passed','failed']:coverage['passRate']=1.0 if outcome=='passed' else 0.0
 report=copy.deepcopy(POS['result-evals.grade'])
 instance={'checkId':'check-a','revision':{'kind':'Mixed','contextEpoch':'0','sources':[],'reason':'No complete historical manifest'},'outcome':outcome,'coverage':copy.deepcopy(coverage),'detail':'Fixture evidence'}
 report['value'].update(outcome=outcome,coverage=copy.deepcopy(coverage),runs=[{'sessionId':'session-a','outcome':outcome,'coverage':copy.deepcopy(coverage),'instances':[instance]}])
 case('eval-explicit-outcome-'+outcome,'operation-result',report)
mutate('eval-retains-observed-record-field','eval-explicit-outcome-passed',['value','runs',0,'instances',0,'observedValue'],{'value':{'state':'complete','review':{'findings':0}}},typed=True,schema=True)
mutate('eval-retains-observed-json-null','eval-explicit-outcome-passed',['value','runs',0,'instances',0,'observedValue'],{'value':None},typed=True,schema=True)
mutate('reject-eval-graded-ungraded-reason','eval-explicit-outcome-unclear',['value','coverage','ungradedReasons',0,'outcome'],'passed',typed=False,schema=True)
mutate('reject-eval-wrong-reason-count','eval-explicit-outcome-unclear',['value','coverage','ungradedReasons',0,'count'],'2',typed=False,schema=True)
mutate('reject-eval-rate-using-eligible','eval-explicit-outcome-passed',['value','coverage','passRate'],0.5,typed=False,schema=True)

mutate('reject-self-human','input-approvals.record_human_decision-Command',['body','human'],True)
mutate('reject-policy-grant','input-process.execute-Command',['body','grant'],{'allowAll':True})
mutate('reject-raw-credential','input-router.configure-Command',['body','apiKey'],'not-a-real-key')
mutate('reject-forged-attribution','input-router.decide-Command',['body','attribution'],{'kind':'Workspace','sessionId':'fake'})
mutate('reject-forged-price-origin','input-router.price_override-Command',['body','price','origin'],'ProviderReported')
mutate('reject-forged-setting-source','input-settings.save_revision-Command',['body','entries',0,'sourceScope'],{'kind':'Workspace'})
mutate('reject-job-cap','input-jobs.create-Command',['body','spendingLimitUsd'],'1')
mutate('reject-child-pause','input-runs.stop-Command',['body','kind'],'agents.pause')
mutate('reject-global-cap','input-agents.delegate-Command',['body','globalCap'],10)
mutate('reject-unknown-op','input-projects.get-Query',['body','kind'],'workspace.erase_drive')
mutate('reject-command-with-query-mode','input-projects.create-Command',['mode'],'Query')
mutate('reject-query-with-command-mode','input-projects.get-Query',['mode'],'Command')
mutate('reject-browser-create-query','input-browser.sessions-Command',['mode'],'Query')
mutate('reject-negative-limit','input-projects.list-Query',['body','page','limit'],-1)
mutate('reject-oversize-page','input-projects.list-Query',['body','page','limit'],501)
mutate('reject-invalid-counter','input-projects.edit-Command',['body','expectedRevision'],'01')
mutate('reject-counter-range','input-projects.edit-Command',['body','expectedRevision'],'9223372036854775808',schema=True)
mutate('reject-parent-path','input-git.diff-Query',['body','paths'],['../secret'])
mutate('reject-absolute-root','input-process.execute-Command',['body','spec','workingDirectory','relative'],'/tmp')  # dev-host: allow-path rejection fixture: an absolute working folder the contract must refuse
# A task belongs to its project; feature association and assignment parentage are separate.
mutate('accept-task-without-feature','input-tasks.create-Command',['body','parentId'],DELETE,typed=True,schema=True)
mutate('accept-task-null-feature','input-tasks.create-Command',['body','parentId'],None,typed=True,schema=True)
mutate('reject-task-without-project','input-tasks.create-Command',['body','projectId'],DELETE)
mutate('accept-issue-delegation-without-cards','input-agents.delegate-Command',['body','taskIds'],[],typed=True,schema=True)
mutate('accept-standalone-task-record','result-tasks.get',['value','parentId'],DELETE,typed=True,schema=True)
obj=copy.deepcopy(POS['result-tasks.get']);obj['value']['kind']='Issue';obj['value'].pop('parentId',None)
case('accept-issue-through-task-operation','operation-result',obj)
mutate('reject-delegation-without-root','input-agents.delegate-Command',['body','rootId'],DELETE)
mutate('reject-feature-task-only-patch','input-features.edit-Command',['body','changes','inheritsRequirementIds'],['requirement-a'])
mutate('reject-double-assignment','input-tasks.assign-Command',['body','assignmentId'],'assignment-a',schema=True)
mutate('reject-same-status-delete','input-workflows.reassign_and_remove-Command',['body','destinationStatusId'],'id-a',schema=True)
mutate('reject-replacement-without-revision','input-documents.import-Command',['body','replaceDocumentId'],'document-a',schema=True)
mutate('reject-empty-knowledge','input-knowledge.record-Command',['body','batch','claims'],[],schema=True)
mutate('reject-empty-frontier','input-knowledge.expand_frontier-Query',['body','query','entityIds'],[],schema=True)
mutate('reject-duplicate-tier-members','input-router.configure-Command',['body','action'],{'kind':'Tier','tier':'Max','expectedRevision':'1','memberIds':['a','a']},schema=True)
mutate('reject-SystemOne-in-chat','input-router.configure-Command',['body','action'],{'kind':'Model','model':{**sample('RouteModel'),'endpointProfile':'SystemOne'}},schema=True)
mutate('reject-unrecognized-question','input-router.decide-Command',['body','questions',0,'question'],{'kind':'Execute','command':'rm'})
mutate('reject-single-choice','input-router.decide-Command',['body','questions',0,'question','criteria'],[{'name':'one'}],schema=True)
mutate('reject-duplicate-choice-name','input-router.decide-Command',['body','questions',0,'question','criteria'],[{'name':'same'},{'name':'same','description':'different'}],schema=True)
mutate('reject-queue-action-substitution','input-queue.retry-Command',['body','resolution'],'Reconcile',schema=True)
mutate('reject-prune-without-preview','input-maintenance.prune_messages-Command',['body','previewOnly'],False,schema=True)
mutate('reject-prune-preview-with-confirmation-id','input-maintenance.prune_messages-Command',['body','previewId'],'reviewed',schema=True)
mutate('reject-prune-result-for-another-kind','result-maintenance.prune_messages',['value','kind'],'Sessions',schema=True)
mutate('reject-diagnostics-job-with-explicit-age','input-maintenance.scheduled_prune-Command',['body','retentionDays'],30,schema=True)
mutate('reject-retention-inspection-as-command','input-maintenance.inspect-Query',['mode'],'Command')
confirmation=copy.deepcopy(POS['input-maintenance.prune_messages-Command'])
confirmation['body'].update(previewOnly=False,previewId='reviewed',expectedRevision='1')
case('confirm-exact-operational-retention-preview','domain-request',confirmation)
mutate('reject-page-missing-cursor','result-projects.list',['value','hasMore'],True,schema=True)
mutate('reject-work-result-kind','result-tasks.get',['value','kind'],'Feature',schema=True)
mutate('reject-graph-result-kind','result-code.search',['value','result'],{'kind':'Source','citation':copy.deepcopy(BASE['GraphPage']['result']['nodes'][0]['citation']),'text':'fixture source'},schema=True)
mutate('reject-effort-downgrade','result-router.route',['value','requestedEffort'],'High',schema=True)
# Shared task priority and directed blocking-link candidates.
mutate('accept-task-priority-edit','input-tasks.edit-Command',['body','changes'],{'priority':7},typed=True,schema=True)
mutate('accept-issue-priority-edit','input-issues.edit-Command',['body','changes'],{'priority':7},typed=True,schema=True)
mutate('reject-duplicate-task-order','input-tasks.prioritize-Command',['body','orderedTaskIds'],['task-a','task-a'],schema=True)
mutate('accept-feature-task-order','input-tasks.prioritize-Command',['body','featureId'],'feature-a',typed=True,schema=True)
mutate('reject-empty-task-order','input-tasks.prioritize-Command',['body','orderedTaskIds'],[])
obj=copy.deepcopy(POS['input-tasks.dependency_links-Command']);target=obj['body']['taskId'];obj['body']['replacement']['edges']=[{'predecessor':'blocking-task','successor':target}]
case('accept-one-task-blocks-another','domain-request',obj)
mutate('reject-self-task-dependency','accept-one-task-blocks-another',['body','replacement','edges'],[{'predecessor':target,'successor':target}],schema=True)
mutate('reject-unrelated-target-dependency','accept-one-task-blocks-another',['body','replacement','edges',0,'successor'],'other-task',schema=True)
mutate('reject-duplicate-task-dependency','accept-one-task-blocks-another',['body','replacement','edges'],obj['body']['replacement']['edges']*2,schema=True)
mutate('accept-remove-task-blockers','accept-one-task-blocks-another',['body','replacement','edges'],[],typed=True,schema=True)
# Feature owns one active approved plan and one pending replacement.
obj=copy.deepcopy(POS['result-features.get']);obj['value']['plan']=copy.deepcopy(ART)
obj['value']['approval']={'proposalId':'approved-a','planRevision':'1','planDigest':'a'*64,'state':'Approved'}
obj['value']['pendingPlan']={'revision':'2','draft':sample('PlanDraft'),'approval':{'proposalId':'pending-b','planRevision':'2','planDigest':'b'*64,'state':'Pending'}}
case('active-plan-with-pending-revision','operation-result',obj)
mutate('active-plan-with-rejected-revision','active-plan-with-pending-revision',['value','pendingPlan','approval','state'],'Rejected',typed=True,schema=True)
mutate('reject-approved-draft-left-pending','active-plan-with-pending-revision',['value','pendingPlan','approval','state'],'Approved',schema=True)
mutate('reject-stale-draft-approval','active-plan-with-pending-revision',['value','pendingPlan','approval','planRevision'],'1',schema=True)
mutate('reject-pending-plan-on-issue','active-plan-with-pending-revision',['value','kind'],'Issue',schema=True)
mutate('reject-pending-active-approval','active-plan-with-pending-revision',['value','approval','state'],'Pending',schema=True)
obj=copy.deepcopy(POS['result-features.get']);obj['value']['pendingPlan']={'revision':'1','draft':sample('PlanDraft')}
case('initial-plan-awaiting-first-approval','operation-result',obj)
# Four SystemOne forms and a descriptor-bound extension, plus entity/evidence-only writes.
for kind in ['Choice','Noul','Score','Box','Extension']:
 obj=copy.deepcopy(POS['input-router.decide-Command']);fs=TYPES['DecisionQuestion']['variants'][kind]
 question={'kind':kind,**{camel(n):sample(t) for n,t in fs.items() if not t.startswith('?')}}
 if kind=='Choice':question['criteria']=[{'name':'yes'},{'name':'no'}]
 if kind=='Score':question['criteria']=['low','high']
 obj['body']['questions']=[{'name':'fixture','question':question}];case('decision-'+kind,'domain-request',obj)
_decision=copy.deepcopy(POS['decision-Noul']);_decision['schemaRevision']=4
case('decision-current-exact','domain-request.r4',_decision)
_decision['body'].pop('modelId');_decision['body'].pop('expectedModelRevision')
_decision['body']['usePool']=True
_decision['body']['questions'][0]['question']['instructionParts']=[{'type':'image_url','image_url':{'url':'https://fixture.invalid/photo.png'}}]
case('decision-current-pool','domain-request.r4',_decision)
case('decision-pool-reject-false','domain-request.r4',{**_decision,'body':{**_decision['body'],'usePool':False}},False,False)
case('decision-pool-reject-model','domain-request.r4',{**_decision,'body':{**_decision['body'],'modelId':'jev'}},False,False)
_decision['schemaRevision']=1
case('decision-reject-pool-under-legacy-revision','domain-request',_decision,False,False)
for key,t in [('entities','KnowledgeEntityDraft'),('evidence','SourceEvidence')]:
 obj=copy.deepcopy(POS['input-knowledge.record-Command']);obj['body']['batch']['claims']=[];obj['body']['batch'][key]=[sample(t)];case('knowledge-'+key+'-only','domain-request',obj)
# Explicit price semantics: reported zero is distinct from local free and untracked.
for kind,origin,amount in [('Reported','ProviderReported','0'),('Free','LocalFree','0'),('Untracked','Untracked',None),('Estimated','OfficialSnapshot','0.12')]:
 obj=copy.deepcopy(POS['result-router.usage']);item=sample('UsageItem');item.update(priceKind=kind,priceOrigin=origin)
 if amount is None:item.pop('amountUsd',None)
 else:item['amountUsd']=amount
 obj['value']['items']=[item];case('usage-'+kind,'operation-result',obj)
mutate('reject-untracked-as-priced','usage-Untracked',['value','items',0,'amountUsd'],'0',schema=True)
mutate('reject-remote-as-local-free','usage-Free',['value','items',0,'priceOrigin'],'ProviderReported',schema=True)
# Reply/receipt/completion paths retain absence-of-ack and outcome uncertainty.
FAULT={'code':'PermissionDenied','retry':'Never','correlationId':'correlation-a','blockerIds':[]}
case('query-typed-result','domain-query-reply',{'kind':'Result','protocol':'1.0-draft.1','queryId':'query-a','stamp':STAMP,'result':result('projects.get','ProjectRecord')})
case('query-permission-denied','domain-query-reply',{'kind':'Rejected','protocol':'1.0-draft.1','queryId':'query-a','fault':FAULT})
RECEIPT={'commandId':'command-a','committedSequence':'1','acceptedAtMs':'1','requestDigest':'a'*64,'operationId':'operation-a','decision':{'kind':'Accepted','operationId':'operation-a'}}
case('command-recorded-accepted','domain-command-reply',{'kind':'Recorded','protocol':'1.0-draft.1','receipt':RECEIPT,'replayed':False})
case('command-status-unknown','domain-command-reply',{'kind':'CommandStatusUnknown','protocol':'1.0-draft.1','requestKey':'request-a','correlationId':'correlation-a'})
case('command-pre-admission-rejection','domain-command-reply',{'kind':'Rejected','protocol':'1.0-draft.1','requestKey':'request-a','code':'PermissionDenied','retry':'Never','correlationId':'correlation-a'})
mutate('reject-accepted-operation-mismatch','command-recorded-accepted',['receipt','operationId'],'another',schema=True)
mutate('reject-permission-blind-retry','query-permission-denied',['fault','retry'],'SameCommand',schema=True)
conflict=copy.deepcopy(POS['query-permission-denied']);conflict['fault'].update(code='RevisionConflict',retry='RefreshAndNewRequest',targetId='project-a',targetKind='project',revisionDimension='work',expectedRevision='1',currentRevision='2')
case('conflict-identifies-revision-dimension','domain-query-reply',conflict)
mutate('reject-conflict-without-dimension','conflict-identifies-revision-dimension',['fault','revisionDimension'],DELETE,schema=True)
mutate('reject-conflict-without-target-kind','conflict-identifies-revision-dimension',['fault','targetKind'],DELETE,schema=True)

case('completion-succeeded','operation-completion',{'kind':'Succeeded','protocol':'1.0-draft.1','operationId':'operation-a','revision':'1','result':result('projects.create','ProjectRecord')})
case('completion-outcome-unknown','operation-completion',{'kind':'OutcomeUnknown','protocol':'1.0-draft.1','operationId':'operation-a','revision':'1','correlationId':'correlation-a'})
case('completion-failed','operation-completion',{'kind':'Failed','protocol':'1.0-draft.1','operationId':'operation-a','revision':'1','fault':{**FAULT,'code':'OutcomeUnknown','retry':'ReconcileOperation'}})
mutate('reject-unknown-as-retry','completion-failed',['fault','retry'],'SameCommand',schema=True)
# Dynamic payloads have explicit secondary byte/depth/node/schema checks.
obj=copy.deepcopy(POS['input-router.decide-Command']);obj['body']['state']={'body':'x'*524289};case('reject-large-dynamic-state','domain-request',obj,False,True)
obj=copy.deepcopy(POS['input-router.decide-Command']);raw=json.dumps(obj,separators=(',',':')).replace('"input":"fixture"','"input":"one","input":"two"')
CASES.append({'id':'reject-nested-duplicate-member','entry':'domain-request','raw':raw,'typedValid':False,'schemaValid':False})
# Current user decisions: separate Anthropic profiles, human risk intent and removed engine.
for profile in ['AnthropicMessages','ClaudeSubscriptionMessages']:
 obj=copy.deepcopy(POS['input-router.configure-Command']);obj['body']['action']={'kind':'Connection','name':'fixture','profile':profile,'endpoint':'https://api.anthropic.com','credentialRef':'fixture-secret-ref'};case('anthropic-profile-'+profile,'domain-request',obj)
for accepted in [True,False]:
 obj=copy.deepcopy(POS['input-router.configure-Command']);obj['body']['action']={'kind':'SubscriptionRisk','connectionId':'connection-a','expectedRevision':'1','noticeSha256':'a'*64,'accepted':accepted};case('subscription-risk-'+str(accepted),'domain-request',obj)
mutate('reject-risk-without-notice','subscription-risk-True',['body','action','noticeSha256'],DELETE)
mutate('reject-risk-forged-actor','subscription-risk-True',['body','action','actorId'],'human-a')
obj=copy.deepcopy(POS['input-schemas.configure-Command']);obj['body']['config']['engine']='Helix';case('reject-removed-helix-reader','domain-request',obj,False,False)

# Incoming MCP administration cannot embed raw credentials or assert human authority.
mutate('reject-mcp-server-raw-token','input-mcp_server.configure-Command',['body','token'],'synthetic-not-a-token')
mutate('reject-mcp-client-self-human','input-mcp_server.set_client_access-Command',['body','human'],True)
mutate('reject-mcp-client-role-injection','input-mcp_server.set_client_access-Command',['body','action','role'],'Human')
mutate('reject-mcp-server-public-bind','input-mcp_server.configure-Command',['body','bindAddress'],'0.0.0.0')
mutate('reject-mcp-admin-query-command','input-mcp_server.configure-Command',['mode'],'Query')
# Interview refinements: explicit association, app-wide pacing and exact-head review completion.
mutate('issue-create-with-feature','input-issues.create-Command',['body','featureId'],'feature-a',True,True)
obj=copy.deepcopy(POS['input-tasks.set_feature-Command']);obj['body'].update(featureId='feature-a',clearFeature=False)
case('set-task-feature','domain-request',obj)
mutate('reject-membership-set-and-clear','set-task-feature',['body','clearFeature'],True,schema=True)
mutate('reject-membership-neither','input-tasks.set_feature-Command',['body','clearFeature'],False,schema=True)
obj=copy.deepcopy(POS['input-settings.save_revision-Command'])
obj['body']['scope']={'kind':'Workspace'}
obj['body']['entries'][0].update(key='github.issueTriageIntervalSeconds')
obj['body']['entries'][0]['value']['value']=1800
case('app-wide-issue-triage-interval','domain-request',obj)
mutate('reject-project-triage-override','app-wide-issue-triage-interval',['body','scope'],{'kind':'Project','projectId':'project-a'},schema=True)
for bad in [0,-1,1.5,'1800']:
 mutate('reject-invalid-triage-interval-'+str(bad),'app-wide-issue-triage-interval',['body','entries',0,'value','value'],bad,schema=True)
review=copy.deepcopy(POS['result-reviews.inspect'])
source=sample('ReviewSourceEvidence')
source.update(state='Completed',completedAt='1',findingCount='0',zeroFindingsConfirmed=True,
              findingsCoverage={'state':'Complete','gaps':[],'moreGaps':False},headDigest=review['value']['headDigest'])
review['value'].update(state='Ready',sources=[source])
case('review-ready-explicit-zero-findings','operation-result',review)
mutate('reject-review-ready-no-source','review-ready-explicit-zero-findings',['value','sources'],[],schema=True,entry='operation-result')
mutate('reject-review-silence-as-zero-findings','review-ready-explicit-zero-findings',['value','sources',0,'zeroFindingsConfirmed'],False,schema=True,entry='operation-result')
mutate('reject-review-wrong-head','review-ready-explicit-zero-findings',['value','sources',0,'headDigest'],'b'*64,schema=True,entry='operation-result')
mutate('reject-review-partial-findings','review-ready-explicit-zero-findings',['value','sources',0,'findingsCoverage','state'],'Partial',schema=True,entry='operation-result')
mutate('review-in-app-fallback-evidence','review-ready-explicit-zero-findings',['value','sources',0,'sourceKind'],'InAppFallback',True,True,entry='operation-result')
# Schema revision 2 (artifact tags). A request negotiates it with the envelope member
# schemaRevision; `<entry>.r2` documents describe revision 2. Revision-1 shapes stay strict.
def recorded(id):return json.loads(next(c['raw'] for c in ALL if c['id']==id))
save,listing=recorded('artifact-Save'),recorded('artifact-query-List')
def r2(base,path,tags,revision=2):
 obj=copy.deepcopy(base)
 if revision is not None:obj['schemaRevision']=revision
 if tags is not DELETE:obj[path]['tags']=tags
 return obj
case('r2-save-with-tags','artifact-command-request.r2',r2(save,'command',['release','evidence']))
case('r2-save-without-tags','artifact-command-request.r2',r2(save,'command',DELETE))
case('r2-save-tag-bounds','artifact-command-request.r2',r2(save,'command',['t'+str(i).zfill(63) for i in range(32)]))
case('r2-list-by-tags','artifact-query-request.r2',r2(listing,'query',['evidence','release']))
case('r1-explicit-revision-save','artifact-command-request',r2(save,'command',DELETE,1))
case('r1-save-negotiating-revision-2','artifact-command-request',r2(save,'command',DELETE))
case('reject-r1-save-tags','artifact-command-request',r2(save,'command',['evidence'],None),False,False)
case('reject-r1-explicit-save-tags','artifact-command-request',r2(save,'command',['evidence'],1),False,False)
case('reject-r1-list-tags','artifact-query-request',r2(listing,'query',['evidence'],None),False,False)
case('reject-r2-save-not-negotiated','artifact-command-request.r2',r2(save,'command',['evidence'],None),False,False)
case('reject-r2-too-many-tags','artifact-command-request.r2',r2(save,'command',['t'+str(i) for i in range(33)]),False,False)
case('reject-r2-duplicate-tags','artifact-command-request.r2',r2(save,'command',['evidence','evidence']),False,False)
case('reject-r2-empty-tag','artifact-command-request.r2',r2(save,'command',['']),False,False)
case('reject-r2-long-tag','artifact-command-request.r2',r2(save,'command',['x'*65]),False,False)
case('reject-r2-null-tags','artifact-command-request.r2',r2(save,'command',None),False,False)
case('reject-r2-duplicate-filter-tags','artifact-query-request.r2',r2(listing,'query',['a','a']),False,False)
case('reject-revision-as-string','artifact-command-request',{**save,'schemaRevision':'2'},False,False)
case('reject-revision-zero','artifact-command-request',{**save,'schemaRevision':0},False,False)
case('reject-revision-above-range','artifact-command-request',{**save,'schemaRevision':70000},False,False)
# JSON Schema 2020-12 "integer" matches any number with a zero fractional part, so no schema can
# refuse the spelling 1.0; the typed reader refuses it like every other integer member.
case('reject-revision-float-spelling','artifact-command-request',{**save,'schemaRevision':1.0},False,True)
record=copy.deepcopy(POS['result-artifacts.save']['value'])
case('r2-result-artifacts.save','operation-result.r2',{'kind':'artifacts.save','value':{**record,'tags':['evidence','release']}})
case('r2-result-artifacts.list','operation-result.r2',{'kind':'artifacts.list','value':{'items':[{**record,'tags':['evidence']},{**record,'tags':[]}],'hasMore':False}})
case('r1-result-artifacts.list-items','operation-result',{'kind':'artifacts.list','value':{'items':[record],'hasMore':False}})
case('reject-r1-result-tags','operation-result',{'kind':'artifacts.save','value':{**record,'tags':['evidence']}},False,False)
case('reject-r1-list-result-tags','operation-result',{'kind':'artifacts.list','value':{'items':[{**record,'tags':[]}],'hasMore':False}},False,False)
# Schema revision 2 (history and sessions): tail checkpoints, the command aggregate, the project
# change feed, tool invocations, structured lineage attribution and briefing item/paths/budget.
events=recorded('event-query');events['query'].pop('after')
def at(obj,revision):
 obj=copy.deepcopy(obj)
 if revision is not None:obj['schemaRevision']=revision
 return obj
project_feed=at(events,2);project_feed['query'].pop('rootId');project_feed['query']['projectId']='project-a'
case('r2-events-root','query-request.r2',at(events,2))
case('r2-events-project','query-request.r2',project_feed)
case('r1-events-root-explicit','query-request',at(events,1))
unnegotiated=at(project_feed,None);unnegotiated.pop('schemaRevision')
case('reject-r1-events-project','query-request',unnegotiated,False,False)
case('reject-r1-explicit-events-project','query-request',at(project_feed,1),False,False)
both=copy.deepcopy(project_feed);both['query']['rootId']='root-a'
case('reject-r2-events-root-and-project','query-request.r2',both,False,False)
neither=copy.deepcopy(project_feed);neither['query'].pop('projectId')
case('reject-r2-events-no-scope','query-request.r2',neither,False,False)
null_project=copy.deepcopy(project_feed);null_project['query']['projectId']=None
case('reject-r2-events-null-project','query-request.r2',null_project,False,False)
decision=recorded('decision-event')
command_event={**decision,'aggregate':{'kind':'command','id':'cmd-a'},'aggregateRevision':'1','aggregateRevisionKind':'Command'}
work_event={**decision,'aggregate':{'kind':'root','id':'root-a'},'aggregateRevisionKind':'Work'}
def page(items,checkpoint='cursor-a',more=False):
 v={'items':items,'hasMore':more}
 if more:v['nextCursor']=checkpoint
 if checkpoint is not None:v['checkpoint']=checkpoint
 return v
case('r2-result-history.events','operation-result.r2',{'kind':'history.events','value':page([work_event,command_event])})
case('r2-result-history.events-more','operation-result.r2',{'kind':'history.events','value':page([command_event],'cursor-b',True)})
case('r2-result-history.events-empty-tail','operation-result.r2',{'kind':'history.events','value':page([])})
case('reject-r1-result-command-aggregate','operation-result',{'kind':'history.events','value':page([command_event],None)},False,False)
case('reject-r1-result-checkpoint','operation-result',{'kind':'history.events','value':page([work_event])},False,False)
mismatch=page([command_event],'cursor-b',True);mismatch['checkpoint']='cursor-c'
case('reject-r2-checkpoint-not-next-cursor','operation-result.r2',{'kind':'history.events','value':mismatch},False,True)
case('reject-r2-command-aggregate-revision','operation-result.r2',{'kind':'history.events','value':page([{**command_event,'aggregateRevision':'2'}])},False,True)
case('reject-r2-command-aggregate-other-command','operation-result.r2',{'kind':'history.events','value':page([{**command_event,'aggregate':{'kind':'command','id':'cmd-b'}}])},False,True)
case('reject-r2-command-kind-without-command','operation-result.r2',{'kind':'history.events','value':page([{**work_event,'aggregateRevisionKind':'Command'}])},False,True)
attribution={'actorId':'actor-a','occurredAtMs':'1793570000000','repositoryId':'repo-a','revision':'a'*40}
lineage=sample('LineageRecord');evidence=sample('EvidenceLink');vcs=sample('AttributedGitLink')
case('r2-result-history.work_lineage','operation-result.r2',{'kind':'history.work_lineage','value':page([{**lineage,**attribution},lineage])})
case('r2-result-history.evidence_links','operation-result.r2',{'kind':'history.evidence_links','value':page([{**evidence,'actorId':'actor-a','occurredAtMs':'1'}])})
case('r2-result-history.git_links','operation-result.r2',{'kind':'history.git_links','value':page([{**vcs,'actorId':'actor-a','occurredAtMs':'1'}])})
case('reject-r1-lineage-attribution','operation-result',{'kind':'history.work_lineage','value':page([{**lineage,**attribution}],None)},False,False)
case('reject-r1-vcs-link-actor','operation-result',{'kind':'history.git_links','value':page([{**vcs,'actorId':'actor-a'}],None)},False,False)
case('reject-r2-vcs-link-revision-member','operation-result.r2',{'kind':'history.git_links','value':page([{**vcs,'revision':'a'*40}])},False,False)
usage=sample('UsageItem')
tool={'sequence':'4','callId':'entry-call-a','sessionId':'session-a','toolName':'tasks.edit','outcome':'Failed','durationMs':'120','errorCode':'conflict','actorId':'actor-a','occurredAtMs':'1793570000000'}
waiting={'sequence':'4','callId':'entry-call-b','sessionId':'session-a','toolName':'releases.publish','outcome':'ApprovalRequired','operationId':'operation-a','actorId':'actor-a','occurredAtMs':'1793570000000'}
case('r2-result-history.tool_usage','operation-result.r2',{'kind':'history.tool_usage','value':{**page([usage]),'itemSequences':['5'],'toolInvocations':[tool,waiting]}})
case('reject-r2-usage-sequence-count','operation-result.r2',{'kind':'history.tool_usage','value':{**page([usage]),'itemSequences':[],'toolInvocations':[]}},False,True)
case('reject-r1-usage-sequences','operation-result',{'kind':'history.tool_usage','value':{**page([usage],None),'itemSequences':['5']}},False,False)
case('reject-r2-tool-invocation-without-sequence','operation-result.r2',{'kind':'history.tool_usage','value':{**page([]),'toolInvocations':[{k:v for k,v in tool.items() if k!='sequence'}]}},False,False)
case('r1-result-history.tool_usage-usage','operation-result',{'kind':'history.tool_usage','value':page([usage],None)})
case('reject-r1-tool-invocations','operation-result',{'kind':'history.tool_usage','value':{**page([usage],None),'toolInvocations':[tool]}},False,False)
case('reject-r2-tool-invocation-outcome','operation-result.r2',{'kind':'history.tool_usage','value':{**page([]),'toolInvocations':[{**tool,'outcome':'Succeeded'}]}},False,False)
case('reject-r2-usage-page-continuation','operation-result.r2',{'kind':'history.tool_usage','value':{'items':[],'hasMore':True,'checkpoint':'cursor-a'}},False,True)
def domain(name,revision=2,**extra):
 obj=request(name,'Query')
 if revision is not None:obj['schemaRevision']=revision
 obj['body'].update(extra);return obj
# Canonical selected-work import contracts use revision 34. The signed revision-2 frames
# appear in the operation-specific compatibility documents below.
import_config={**sample('ImportConfig'),'allowScheduledDelta':True}
import_run={**sample('ImportRun'),'previewDigest':sample('Digest'),'sourceNamespace':'codegraph-source',
            'mode':'Delta','updatedSinceMs':'1000','processed':'1','total':'1'}
for name,fields,value in [
 ('imports.preview',{'config':import_config,'mode':'Delta','updatedSinceMs':'1000'},import_run),
 ('imports.configure',{'config':import_config,'approve':True},sample('MutationSummary')),
 ('imports.apply',{},import_run),
 ('imports.runs',{'sourceNamespace':'codegraph-source'},{'items':[import_run],'hasMore':False}),
 ('imports.inspect',{},import_run),
 ('imports.settings',{'proposal':import_config},{**sample('ImportSettingsView'),'config':import_config}),
 ('imports.sync',{},import_run),
]:
 frame=request(name,OPS[name]['mode'])
 frame['schemaRevision']=34
 frame['body'].update(fields)
 case('dw54-r34-input-'+name,'domain-request.r34',frame)
 case('dw54-r34-result-'+name,'operation-result.r34',{'kind':name,'value':value})
 # An unrelated earlier revision cannot borrow import fields or introduce an operation.
 if fields or OPS[name].get('introducedRevision',1)>1:
  case('reject-dw54-r3-input-'+name,'domain-request.r3',{**frame,'schemaRevision':3},False,False)
 if name!='imports.configure':
  case('reject-dw54-r3-result-'+name,'operation-result.r3',{'kind':name,'value':value},False,False)

for name in ['history.work_lineage','history.git_links','history.evidence_links','history.tool_usage']:
 case('r2-input-'+name,'domain-request.r2',domain(name))
case('r2-input-sessions.briefing','domain-request.r2',domain('sessions.briefing',item='root-a',paths=['src/lib.rs','crates/core'],budgetTokens=1500))
case('r2-input-sessions.briefing-plain','domain-request.r2',domain('sessions.briefing'))
case('r1-input-sessions.briefing-explicit','domain-request',domain('sessions.briefing',1))
case('reject-r1-briefing-budget','domain-request',domain('sessions.briefing',None,budgetTokens=1500),False,False)
case('reject-r1-briefing-item','domain-request',domain('sessions.briefing',1,item='root-a'),False,False)
case('reject-r2-briefing-not-negotiated','domain-request.r2',domain('sessions.briefing',None,paths=['src']),False,False)
case('reject-r2-briefing-zero-budget','domain-request.r2',domain('sessions.briefing',budgetTokens=0),False,False)
case('reject-r2-briefing-budget-above-bound','domain-request.r2',domain('sessions.briefing',budgetTokens=1000001),False,False)
case('reject-r2-briefing-empty-paths','domain-request.r2',domain('sessions.briefing',paths=[]),False,False)
case('reject-r2-briefing-absolute-path','domain-request.r2',domain('sessions.briefing',paths=['/etc/passwd']),False,False)
case('reject-r2-briefing-parent-path','domain-request.r2',domain('sessions.briefing',paths=['src/../secrets']),False,False)
case('reject-r2-briefing-duplicate-paths','domain-request.r2',domain('sessions.briefing',paths=['src','src']),False,False)
for i,bad in enumerate(['C:/Windows','c:relative','C:\\Windows','\\root','\\\\server\\share','src\\..\\secrets','..\\up','a\\.\\b','a\\\\b','a/\\b','nul\u0000byte']):
 case(f'reject-r2-briefing-platform-path-{i}','domain-request.r2',domain('sessions.briefing',paths=[bad]),False,False)
case('r2-briefing-literal-separators-in-names','domain-request.r2',domain('sessions.briefing',paths=['src/name:part.rs','docs/a..b','x.']))
usage_scope=lambda **kw:domain('history.tool_usage',**kw)
def unrooted(**kw):
 obj=usage_scope(**kw);obj['body'].pop('rootId');return obj
case('r2-input-history.tool_usage-project','domain-request.r2',unrooted(projectId='project-a'))
case('r2-input-history.tool_usage-workspace','domain-request.r2',unrooted(workspace=True))
case('reject-r1-tool_usage-project','domain-request',{**unrooted(projectId='project-a'),'schemaRevision':1},False,False)
case('reject-r2-tool_usage-root-and-project','domain-request.r2',usage_scope(projectId='project-a'),False,False)
case('reject-r2-tool_usage-no-scope','domain-request.r2',unrooted(),False,False)
case('reject-r2-tool_usage-workspace-false','domain-request.r2',unrooted(workspace=False),False,False)
case('reject-r2-briefing-null-item','domain-request.r2',domain('sessions.briefing',item=None),False,False)
case('r2-result-sessions.briefing','operation-result.r2',{'kind':'sessions.briefing','value':{'items':[sample('ContextSource')],'hasMore':False}})
# Schema revision 3 (artifacts): the workspace owner scope for saves and listings, and
# artifacts.tag (a revision-1 operation) replacing an existing artifact's tag set.
def scoped(base,path,revision,workspace=True,project=DELETE):
 obj=copy.deepcopy(base)
 if revision is not None:obj['schemaRevision']=revision
 body=obj[path]
 if project is DELETE:body.pop('projectId',None)
 elif project is not None:body['projectId']=project
 if workspace is not None:body['workspace']=workspace
 return obj
case('r3-save-workspace','artifact-command-request.r3',scoped(r2(save,'command',['evidence']),'command',3))
case('r3-save-project','artifact-command-request.r3',scoped(save,'command',3,None,None))
case('r3-list-workspace','artifact-query-request.r3',scoped(r2(listing,'query',['evidence']),'query',3))
case('r3-list-project','artifact-query-request.r3',scoped(listing,'query',3,None,None))
case('reject-r2-save-workspace','artifact-command-request.r2',scoped(save,'command',2),False,False)
case('reject-r1-list-workspace','artifact-query-request',scoped(listing,'query',None),False,False)
case('reject-r3-save-project-and-workspace','artifact-command-request.r3',scoped(save,'command',3,True,'project-a'),False,False)
case('reject-r3-save-no-scope','artifact-command-request.r3',scoped(save,'command',3,None),False,False)
case('reject-r3-save-workspace-false','artifact-command-request.r3',scoped(save,'command',3,False),False,False)
case('reject-r3-list-null-workspace','artifact-query-request.r3',scoped(listing,'query',3,None)|{'query':{**scoped(listing,'query',3,None)['query'],'workspace':None}},False,False)
tag=request('artifacts.tag','Command')
case('artifacts.tag-clears','domain-request',{**tag,'body':{**tag['body'],'tags':[]}})
case('reject-artifacts.tag-duplicates','domain-request',{**tag,'body':{**tag['body'],'tags':['a','a']}},False,False)
case('reject-artifacts.tag-too-many','domain-request',{**tag,'body':{**tag['body'],'tags':['t'+str(i) for i in range(33)]}},False,False)
case('reject-artifacts.tag-missing-revision','domain-request',{**tag,'body':{k:v for k,v in tag['body'].items() if k!='expectedRevision'}},False,False)
# Schema revision 2 (resources): purpose, priority and create-time capacity/labels on acquire;
# scope, occupancy, lifecycle, queue position and ownership on the records.
def command_at(name,revision=2,**extra):
 obj=request(name,'Command')
 if revision is not None:obj['schemaRevision']=revision
 obj['body'].update(extra);return obj
acquire=dict(purpose='Run the desktop suite',priority='High',capacity=1,labels=['desktop'])
case('r2-input-resources.acquire','domain-request.r2',command_at('resources.acquire',**acquire))
case('r2-input-resources.acquire-plain','domain-request.r2',command_at('resources.acquire'))
case('r1-input-resources.acquire-explicit','domain-request',command_at('resources.acquire',1))
case('reject-r1-acquire-purpose','domain-request',command_at('resources.acquire',None,purpose='p'),False,False)
case('reject-r1-explicit-acquire-priority','domain-request',command_at('resources.acquire',1,priority='High'),False,False)
case('reject-r2-acquire-not-negotiated','domain-request.r2',command_at('resources.acquire',None,priority='Low'),False,False)
case('reject-r2-acquire-unknown-priority','domain-request.r2',command_at('resources.acquire',priority='Urgent'),False,False)
case('reject-r2-acquire-zero-capacity','domain-request.r2',command_at('resources.acquire',capacity=0),False,False)
case('reject-r2-acquire-empty-purpose','domain-request.r2',command_at('resources.acquire',purpose=''),False,False)
case('reject-r2-acquire-null-priority','domain-request.r2',command_at('resources.acquire',priority=None),False,False)
for name in ['resources.renew','resources.release']:
 case('r2-input-'+name,'domain-request.r2',command_at(name))
for name in ['resources.list','resources.holders','resources.waiters']:
 case('r2-input-'+name,'domain-request.r2',domain(name))
# DW-184 revision 22: a workspace caller names the project of a project resource.
for name in ['resources.holders','resources.waiters']:
 case('r22-input-'+name+'-project','domain-request.r22',domain(name,22,projectId='project-a'))
 case('r22-input-'+name,'domain-request.r22',domain(name,22))
 case('reject-r2-input-'+name+'-project','domain-request.r2',domain(name,projectId='project-a'),False,False)
lease_r2={**sample('LeaseRecord'),'units':1,'purpose':'Run the desktop suite','priority':'High','queuePosition':'1','requestedAtMs':'1793570000000','projectId':'project-a','rootId':'root-a','assignmentId':'assignment-a','sessionId':'session-a'}
ended={**sample('LeaseRecord'),'state':'Released','units':1,'priority':'Medium','requestedAtMs':'1','grantedAtMs':'2','renewedAtMs':'3','endedAtMs':'4','endReason':'Expired','ownerUnreachableSinceMs':'3'}
resource_r2={**sample('ResourceRecord'),'scope':'Machine','physical':True,'labels':['desktop'],'used':'1','available':False}
case('r2-result-resources.acquire','operation-result.r2',{'kind':'resources.acquire','value':lease_r2})
case('r2-result-resources.release-ended','operation-result.r2',{'kind':'resources.release','value':ended})
case('r2-result-resources.renew','operation-result.r2',{'kind':'resources.renew','value':{**lease_r2,'state':'Held','fence':'3','grantedAtMs':'2','renewedAtMs':'5'}})
case('r2-result-resources.holders','operation-result.r2',{'kind':'resources.holders','value':{'items':[lease_r2,ended],'hasMore':False}})
case('r2-result-resources.waiters','operation-result.r2',{'kind':'resources.waiters','value':{'items':[{**lease_r2,'state':'Waiting'}],'hasMore':False}})
case('r2-result-resources.list','operation-result.r2',{'kind':'resources.list','value':{'items':[resource_r2,{**sample('ResourceRecord'),'scope':'Project','projectId':'project-a','physical':False,'labels':[],'used':'0','available':True}],'hasMore':False}})
case('reject-r1-result-lease-purpose','operation-result',{'kind':'resources.acquire','value':lease_r2},False,False)
case('reject-r1-result-resource-scope','operation-result',{'kind':'resources.list','value':{'items':[resource_r2],'hasMore':False}},False,False)
case('reject-r2-result-lease-end-reason','operation-result.r2',{'kind':'resources.release','value':{**ended,'endReason':'Stolen'}},False,False)
case('reject-r2-result-resource-scope','operation-result.r2',{'kind':'resources.list','value':{'items':[{**resource_r2,'scope':'Global'}],'hasMore':False}},False,False)
# Schema revision 2 (session times): SessionRecord carries createdAtMs and lastActivityMs for
# Chat History date grouping; every operation returning a session negotiates revision 2.
case('r2-input-sessions.list','domain-request.r2',domain('sessions.list'))
case('r2-input-sessions.get','domain-request.r2',domain('sessions.get'))
for name in ['sessions.start','sessions.end']:
 case('r2-input-'+name,'domain-request.r2',command_at(name))
case('r2-input-sessions.append_message','session-command-request',{'protocol':'1.0-draft.1','requestKey':'request-a','sessionId':'session-a','expectedSessionRevision':'1','content':[{'kind':'Text','text':'Hello'}],'schemaRevision':2})
case('r3-input-sessions.append_message','session-command-request.r3',{
 'protocol':'1.0-draft.1','requestKey':'request-a','sessionId':'session-a',
 'expectedSessionRevision':'1','content':[{'kind':'Text','text':'Hello'}],'schemaRevision':3,
 'replyRoute':{'intent':{'kind':'DevWorksAuto'},'effort':'Default'}})
session_r2={**sample('SessionRecord'),'createdAtMs':'1793570000000','lastActivityMs':'1793570060000'}
for name in ['sessions.get','sessions.start','sessions.end','sessions.append_message']:
 case('r2-result-'+name,'operation-result.r2',{'kind':name,'value':session_r2})
case('r2-result-sessions.list','operation-result.r2',{'kind':'sessions.list','value':{'items':[session_r2,sample('SessionRecord')],'hasMore':False}})
case('reject-r1-result-session-times','operation-result',{'kind':'sessions.get','value':session_r2},False,False)
case('reject-r2-result-session-negative-time','operation-result.r2',{'kind':'sessions.get','value':{**session_r2,'createdAtMs':'-1'}},False,False)
# Schema revision 2 (workspace diagnostics): log filters, attributed run detail on reported
# diagnostics, and health state, metrics (an unavailable value is marked, never zero) and safe
# recovery links on the records.
logs=dict(severity='Warning',outcome='Failed',operation='indexing.repository',operationId='operation-a',correlationId='correlation-a',targetId='repo-a',stage='parse',projectId='project-a',search='timeout',sinceMs='1',untilMs='2',order='Descending')
case('r2-input-workspace.logs','domain-request.r2',domain('workspace.logs',**logs))
case('r2-input-workspace.logs-plain','domain-request.r2',domain('workspace.logs'))
case('r2-input-workspace.diagnostics','domain-request.r2',domain('workspace.diagnostics'))
case('reject-r1-logs-severity','domain-request',domain('workspace.logs',None,severity='Error'),False,False)
case('reject-r2-logs-unknown-order','domain-request.r2',domain('workspace.logs',order='Sideways'),False,False)
case('reject-r2-logs-empty-search','domain-request.r2',domain('workspace.logs',search=''),False,False)
run=dict(operation='indexing.repository',operationId='operation-a',targetKind='repository',targetId='repo-a',stage='parse',sourceRevision='0123abc',attempt='2',startedAtMs='1',finishedAtMs='2',progressCompleted='3',progressTotal='5',outcome='Retryable',errorClass='Timeout',output='helper stderr tail')
case('r2-input-workspace.record_diagnostic','domain-request.r2',command_at('workspace.record_diagnostic',**run))
case('r2-input-workspace.record_diagnostic-plain','domain-request.r2',command_at('workspace.record_diagnostic'))
case('reject-r1-record-diagnostic-stage','domain-request',command_at('workspace.record_diagnostic',None,stage='parse'),False,False)
case('reject-r2-record-diagnostic-unknown-outcome','domain-request.r2',command_at('workspace.record_diagnostic',outcome='Exploded'),False,False)
case('reject-r2-record-diagnostic-unknown-class','domain-request.r2',command_at('workspace.record_diagnostic',errorClass='Gremlins'),False,False)
metric_ok={'name':'walBytes','availability':'Available','value':'4096','unit':'bytes'}
metric_na={'name':'freeBytes','availability':'Unavailable','unit':'bytes','reason':'the volume did not report free space'}
diag_r2={**sample('Diagnostic'),'sequence':'7','recordedAtMs':'1793570000000','actorId':'actor-a','origin':'Host','projectId':'project-a',**{k:v for k,v in run.items() if k!='operationId'},'operationId':'operation-a','health':'Degraded','outputOmittedBytes':'1024','redactions':'1','metrics':[metric_ok,metric_na],'recovery':[{'operation':'queue.retry','label':'Retry the failed delivery','targetKind':'queue_delivery','targetId':'delivery-a'}]}
case('r2-result-workspace.logs','operation-result.r2',{'kind':'workspace.logs','value':{'items':[diag_r2],'hasMore':False}})
case('r2-result-workspace.diagnostics','operation-result.r2',{'kind':'workspace.diagnostics','value':{'items':[{**sample('Diagnostic'),'health':'Unavailable','metrics':[metric_na]}],'hasMore':False}})
case('r2-result-workspace.record_diagnostic','operation-result.r2',{'kind':'workspace.record_diagnostic','value':{**diag_r2,'origin':'Reported'}})
case('reject-r1-result-diagnostic-health','operation-result',{'kind':'workspace.diagnostics','value':{'items':[{**sample('Diagnostic'),'health':'Healthy'}],'hasMore':False}},False,False)
case('reject-r2-result-diagnostic-unknown-health','operation-result.r2',{'kind':'workspace.diagnostics','value':{'items':[{**sample('Diagnostic'),'health':'Fine'}],'hasMore':False}},False,False)
case('r2-result-workspace.logs-tail','operation-result.r2',{'kind':'workspace.logs','value':{'items':[],'hasMore':False,'latestSequence':'7'}})
case('reject-r1-result-logs-tail','operation-result',{'kind':'workspace.logs','value':{'items':[],'hasMore':False,'latestSequence':'7'}},False,False)
case('reject-r2-result-unavailable-metric-zero','operation-result.r2',{'kind':'workspace.diagnostics','value':{'items':[{**sample('Diagnostic'),'metrics':[{**metric_na,'value':'0'}]}],'hasMore':False}},False,True)
case('reject-r2-result-available-metric-without-value','operation-result.r2',{'kind':'workspace.diagnostics','value':{'items':[{**sample('Diagnostic'),'metrics':[{k:v for k,v in metric_ok.items() if k!='value'}]}],'hasMore':False}},False,True)
case('reject-r2-result-progress-over-total','operation-result.r2',{'kind':'workspace.record_diagnostic','value':{**diag_r2,'progressCompleted':'6'}},False,True)
case('reject-r2-result-diagnostic-page-continuation','operation-result.r2',{'kind':'workspace.logs','value':{'items':[],'hasMore':True}},False,True)
case('reject-r2-result-metric-unknown-availability','operation-result.r2',{'kind':'workspace.logs','value':{'items':[{**sample('Diagnostic'),'metrics':[{**metric_ok,'availability':'Maybe'}]}],'hasMore':False}},False,False)
# Schema revision 2 (addons): effective availability apart from configured enablement, kind,
# languages, targets, prerequisites, requested/effective access, configuration, state generation,
# the pending version with its waits and proposal, the rollback predecessor, trust and failure.
prereq={'kind':'package','id':'dotnet-runtime-pack','requirement':'^1.2','required':True,'satisfied':False,'state':'Missing'}
runtime_prereq={'kind':'runtime','id':'dotnet','requirement':'>=8','required':True,'satisfied':True,'state':'Ready','detectedVersion':'8.0.204'}
offer={'version':'1.4.0','manifestDigest':'f'*64,'bundleDigest':'e'*64,'bundleBytes':'1048576','publisherId':'acme','source':'https://packs.example/devworks-index.json','hostTargetSupported':True,'newer':True}
package_r2={**sample('PackageRecord'),'installed':True,'registryRevision':'4','availability':'MissingDependency','availabilityReason':'Required package dotnet-runtime-pack is not installed','packageKind':'LanguagePack','contributions':['dotnet-pack/indexer','dotnet-pack/settings'],'languages':['csharp'],'targets':['aarch64-apple-darwin','x86_64-pc-windows-msvc'],'hostTargetSupported':True,'prerequisites':[prereq,runtime_prereq],'available':[offer],'requestedAccess':['worktree.read','process:dotnet'],'effectiveAccess':['worktree.read'],'configurationRevision':'2','configurationSchema':{'schemaId':'dotnet-pack/config','revision':'1','sha256':'b'*64},'stateGeneration':'3','pendingVersion':'1.3.0','pendingDigest':'c'*64,'pendingWaits':['ExactVersionApproval','Quiescence'],'pendingBundle':ART,'pendingProposalId':'proposal-a','predecessorVersion':'1.1.0','predecessorDigest':'d'*64,'publisherTrusted':False,'signerKey':'e'*64,'failureCode':'StartupTimeout'}
for name in ['addons.install','addons.configure','addons.enable','addons.disable','addons.update','addons.rollback','addons.uninstall']:
 case('r2-result-'+name,'operation-result.r2',{'kind':name,'value':package_r2})
case('r2-result-addons.catalog','operation-result.r2',{'kind':'addons.catalog','value':{'items':[package_r2,{**sample('PackageRecord'),'availability':'Ready'}],'hasMore':False}})
addon_art={'artifactId':'artifact-a','versionId':'version-a','sha256':'a'*64,'byteLength':'8','mediaType':'application/vnd.devworks.package'}
for kind,command in [('Install',{'bundle':addon_art,'expectedRegistryRevision':'1'}),('Update',{'packageId':'fixture','bundle':addon_art,'expectedRegistryRevision':'1'}),('Enable',{'packageId':'fixture','expectedRegistryRevision':'1'}),('Disable',{'packageId':'fixture','expectedRegistryRevision':'1'}),('Rollback',{'packageId':'fixture','targetManifestDigest':'a'*64,'expectedRegistryRevision':'1','expectedStateGeneration':'1'}),('Uninstall',{'packageId':'fixture','expectedRegistryRevision':'1'})]:
 case('r2-input-addons.'+kind.lower(),'addon-command-request',{'protocol':'1.0-draft.1','requestKey':'addon-a','command':{'kind':kind,**command},'schemaRevision':2})
case('r2-input-addons.catalog','domain-request.r2',domain('addons.catalog'))
case('r2-input-addons.configure','domain-request.r2',command_at('addons.configure'))
case('reject-r1-result-package-availability','operation-result',{'kind':'addons.catalog','value':{'items':[package_r2],'hasMore':False}},False,False)
case('reject-r2-result-package-unknown-availability','operation-result.r2',{'kind':'addons.install','value':{**package_r2,'availability':'Starting'}},False,False)
case('reject-r2-result-package-unknown-prerequisite-state','operation-result.r2',{'kind':'addons.catalog','value':{'items':[{**package_r2,'prerequisites':[{**prereq,'state':'Sort-of'}]}],'hasMore':False}},False,False)
case('reject-r2-result-package-offer-missing-digest','operation-result.r2',{'kind':'addons.catalog','value':{'items':[{**package_r2,'available':[{k:v for k,v in offer.items() if k!='manifestDigest'}]}],'hasMore':False}},False,False)
case('reject-r2-result-package-unknown-wait','operation-result.r2',{'kind':'addons.update','value':{**package_r2,'pendingWaits':['Coffee']}},False,False)
case('reject-r2-result-package-prerequisite-missing-satisfied','operation-result.r2',{'kind':'addons.install','value':{**package_r2,'prerequisites':[{k:v for k,v in prereq.items() if k!='satisfied'}]}},False,False)
# Schema revision 3: saved project enablement is readable without erasing existing overrides.
package_r3={**package_r2,'disabledProjects':['project-a','project-b'],'configuration':{'schema':package_r2['configurationSchema'],'value':{'format':'compact','enabled':True}}}
for kind,command in [('Install',{'bundle':addon_art,'expectedRegistryRevision':'1'}),('Update',{'packageId':'fixture','bundle':addon_art,'expectedRegistryRevision':'1'}),('Enable',{'packageId':'fixture','expectedRegistryRevision':'1'}),('Disable',{'packageId':'fixture','expectedRegistryRevision':'1'}),('Rollback',{'packageId':'fixture','targetManifestDigest':'a'*64,'expectedRegistryRevision':'1','expectedStateGeneration':'1'}),('Uninstall',{'packageId':'fixture','expectedRegistryRevision':'1'})]:
 case('r3-input-addons.'+kind.lower(),'addon-command-request',{'protocol':'1.0-draft.1','requestKey':'addon-a','command':{'kind':kind,**command},'schemaRevision':3})
case('r3-input-addons.catalog','domain-request.r3',domain('addons.catalog',3))
case('r3-input-addons.configure','domain-request.r3',command_at('addons.configure',3))
for name in ['addons.install','addons.configure','addons.enable','addons.disable','addons.update','addons.rollback','addons.uninstall']:
 case('r3-result-'+name,'operation-result.r3',{'kind':name,'value':package_r3})
case('r3-result-addons.catalog','operation-result.r3',{'kind':'addons.catalog','value':{'items':[package_r3,{**package_r3,'disabledProjects':[]}],'hasMore':False}})
case('reject-r2-result-package-projects','operation-result.r2',{'kind':'addons.install','value':package_r3},False,False)
case('reject-r3-result-package-invalid-project','operation-result.r3',{'kind':'addons.install','value':{**package_r3,'disabledProjects':['not a project id']}},False,False)
case('reject-r2-result-package-configuration','operation-result.r2',{'kind':'addons.install','value':{**package_r2,'configuration':package_r3['configuration']}},False,False)
case('reject-r3-result-package-invalid-configuration','operation-result.r3',{'kind':'addons.install','value':{**package_r3,'configuration':{'value':{}}}},False,False)
# Schema revision 2 (router availability): with sessionId, the session's current pin, whether
# it is eligible for the asked intent/effort/capabilities and why it was last set.
case('r2-input-router.availability','domain-request.r2',domain('router.availability',sessionId='session-a'))
case('r2-input-router.availability-plain','domain-request.r2',domain('router.availability'))
case('reject-r1-availability-session','domain-request',domain('router.availability',None,sessionId='session-a'),False,False)
case('reject-r2-availability-null-session','domain-request.r2',domain('router.availability',sessionId=None),False,False)
pin_choice={**sample('RouteChoice'),'requestedEffort':'High','effectiveEffort':'High'}
availability_r2={**sample('RouteAvailability'),'pin':pin_choice,'pinEligible':True,'pinReason':'Failover'}
case('r2-result-router.availability','operation-result.r2',{'kind':'router.availability','value':availability_r2})
case('r2-result-router.availability-no-pin','operation-result.r2',{'kind':'router.availability','value':sample('RouteAvailability')})
case('reject-r1-result-availability-pin','operation-result',{'kind':'router.availability','value':availability_r2},False,False)
case('reject-r2-result-availability-pin-effort','operation-result.r2',{'kind':'router.availability','value':{**availability_r2,'pin':{**pin_choice,'effectiveEffort':'Low'}}},False,True)
# Revision 3 retains concrete pin identity; migration observations never claim historical origin.
resolved_pin={**pin_choice,'resolvedUpstreamModelId':'provider/astra-6.1','resolvedEndpointProfile':sample('EndpointKind'),'resolvedIdentityOrigin':'Resolved'}
for name in ['router.route','router.pin']:
 case('r3-input-'+name,'domain-request.r3',command_at(name,3))
 case('r3-result-'+name,'operation-result.r3',{'kind':name,'value':resolved_pin})
case('r3-input-router.availability','domain-request.r3',domain('router.availability',3,sessionId='session-a'))
case('r3-result-router.availability','operation-result.r3',{'kind':'router.availability','value':{**availability_r2,'pin':resolved_pin}})
case('r3-result-pin-migration-observation','operation-result.r3',{'kind':'router.pin','value':{**resolved_pin,'resolvedIdentityOrigin':'Migration25CurrentCatalog'}})
case('r3-result-pin-unknown-identity','operation-result.r3',{'kind':'router.pin','value':{**pin_choice,'resolvedIdentityOrigin':'Unknown'}})
case('r3-result-pin-no-new-history-fields','operation-result.r3',{'kind':'router.pin','value':pin_choice})
case('reject-r1-result-pin-snapshot','operation-result',{'kind':'router.pin','value':resolved_pin},False,False)
case('reject-r2-result-availability-snapshot','operation-result.r2',{'kind':'router.availability','value':{**availability_r2,'pin':resolved_pin}},False,False)
case('reject-r3-result-null-pin-snapshot','operation-result.r3',{'kind':'router.route','value':{**resolved_pin,'resolvedUpstreamModelId':None}},False,False)

# Schema revision 2 (indexing status): freshness, per-language coverage, semantic pack state and
# every overlay with its lifecycle state and snapshot provenance.
oid='0123456789abcdef0123456789abcdef01234567'
freshness={'state':'Stale','indexedCommit':oid,'headCommit':oid,'headRef':'refs/heads/main','indexedAtMs':'1','observedAtMs':'2','configurationCurrent':True,'reasons':['head-moved']}
language={'languageId':'rust','name':'Rust','mode':'Structural','grammar':'tree-sitter-rust 0.24.2','files':'3','structuralFiles':'2','textFiles':'0','parseErrorFiles':'1','skippedFiles':'0'}
pack={'packId':'rust','state':'NotInstalled','languages':['rust'],'note':'the managed Rust pack is not installed'}
overlay={'overlayId':'overlay-a','revision':'3','worktreeId':'worktree-a','state':'Ready','viewId':'view-a','baseCommit':oid,'headCommit':oid,'headRef':'refs/heads/topic','captureDigest':'a'*64,'runId':'operation-a','updatedAtMs':'3','expiresAtMs':'4'}
status_r2={**sample('RepositoryIndexStatus'),'freshness':freshness,'languages':[language],'semanticPacks':[pack],'overlays':[overlay]}
case('r2-input-indexing.status','domain-request.r2',domain('indexing.status'))
case('r2-result-indexing.status','operation-result.r2',{'kind':'indexing.status','value':status_r2})
case('r2-result-indexing.status-plain','operation-result.r2',{'kind':'indexing.status','value':sample('RepositoryIndexStatus')})
case('reject-r1-result-indexing-status-freshness','operation-result',{'kind':'indexing.status','value':status_r2},False,False)
case('reject-r2-result-overlay-unknown-state','operation-result.r2',{'kind':'indexing.status','value':{**status_r2,'overlays':[{**overlay,'state':'Warm'}]}},False,False)
case('reject-r2-result-language-unknown-mode','operation-result.r2',{'kind':'indexing.status','value':{**status_r2,'languages':[{**language,'mode':'Semantic'}]}},False,False)
# Schema revision 2 (unified Knowledge, DW-30): entry kinds, lifecycle, provenance, verification
# and lesson state on claims; lesson drafts, origin and source revisions on writes; filters,
# previews, challenge resolution and promote actions on inputs.
for name in ['knowledge.search','knowledge.read','knowledge.diagnostics','knowledge.subgraph','knowledge.entity_bundle','knowledge.entity_graph','knowledge.claim_bundle','knowledge.expand_frontier','knowledge.query','knowledge.tagged_lessons']:
 case('r2-input-'+name,'domain-request.r2',domain(name))
for name in ['knowledge.record','knowledge.revise','knowledge.verify','knowledge.challenge','knowledge.promote']:
 case('r2-input-'+name,'domain-request.r2',command_at(name))
case('r2-input-knowledge.search-filters','domain-request.r2',domain('knowledge.search',states=['Active','Retracted'],entryKinds=['Gotcha'],source='session-a',stale=True))
case('r2-input-knowledge.tagged_lessons-views','domain-request.r2',domain('knowledge.tagged_lessons',ruleStates=['Effective'],activity='reviewing',view='Undelivered'))
case('r2-input-knowledge.diagnostics-preview','domain-request.r2',domain('knowledge.diagnostics',sourceId='source-a'))
case('r2-input-knowledge.diagnostics-import','domain-request.r2',domain('knowledge.diagnostics',importSource=ART,importSchema=BASE['SchemaRef']))
lesson_draft={'source':'RelayedReview','sourceRef':'review-1','quotedWords':'Always run fmt','applicability':{'activities':['implementing'],'paths':['src/lib.rs'],'tools':[],'repositoryIds':[]}}
r2_claim={**sample('ClaimDraft'),'kind':'Lesson','entryKind':'Lesson','origin':'User','originRef':'message-a','lesson':lesson_draft,'sourceRevision':'commit-a'}
case('r2-input-knowledge.record-lesson','domain-request.r2',command_at('knowledge.record',batch={'entities':[],'claims':[r2_claim],'evidence':[{**sample('SourceEvidence'),'sourceRevision':'commit-a'}]}))
case('r2-input-knowledge.verify-revision','domain-request.r2',command_at('knowledge.verify',sourceRevision='commit-b'))
case('r2-input-knowledge.challenge-resolve','domain-request.r2',command_at('knowledge.challenge',resolveChallengeId='challenge-a',outcome='Retire'))
case('r2-input-knowledge.promote-address','domain-request.r2',command_at('knowledge.promote',action='Address',address={'kind':'Test','name':'fmt_check','reference':'ci.yml'}))
case('reject-r1-knowledge.search-states','domain-request',domain('knowledge.search',None,states=['Active']),False,False)
case('reject-r1-knowledge.record-lesson','domain-request',command_at('knowledge.record',None,batch={'entities':[],'claims':[r2_claim],'evidence':[]}),False,False)
case('reject-r2-knowledge.search-unknown-state','domain-request.r2',domain('knowledge.search',states=['Archived']),False,False)
case('reject-r2-knowledge.promote-unknown-action','domain-request.r2',command_at('knowledge.promote',action='Approve'),False,False)
case('reject-r2-knowledge.lesson-unknown-source','domain-request.r2',command_at('knowledge.record',batch={'entities':[],'claims':[{**r2_claim,'lesson':{**lesson_draft,'source':'Human'}}],'evidence':[]}),False,False)
case('reject-r2-knowledge.lesson-absolute-path','domain-request.r2',command_at('knowledge.record',batch={'entities':[],'claims':[{**r2_claim,'lesson':{**lesson_draft,'applicability':{**lesson_draft['applicability'],'paths':['/etc/passwd']}}}],'evidence':[]}),False,False)
lesson_record={'ruleState':'Effective','effect':'UserInstruction','effectiveAtMs':'5','source':'RelayedReview','sourceRef':'review-1','quotedWords':'Always run fmt','applicability':lesson_draft['applicability'],'recurrence':'1','recurrenceThreshold':'3','challenges':[{'id':'challenge-a','state':'Open','reason':'Breaks CI','evidenceIds':[],'authorId':'actor-a','openedAtMs':'6'}],'addressedBy':[{'kind':'Test','name':'fmt_check'}],'deliveredSessions':'2','lastDeliveredAtMs':'7'}
claim_r2={**sample('KnowledgeClaim'),'kind':'Lesson','entryKind':'Lesson','lifecycle':'Active','origin':'User','autonomous':False,'authorId':'actor-a','createdAtMs':'1','updatedAtMs':'2','stale':False,'lesson':lesson_record}
case('r2-result-knowledge.search','operation-result.r2',{'kind':'knowledge.search','value':{'items':[claim_r2],'hasMore':False}})
case('r2-result-knowledge.tagged_lessons','operation-result.r2',{'kind':'knowledge.tagged_lessons','value':{'items':[claim_r2],'hasMore':False}})
bundle_r2={**sample('KnowledgeBundle'),'claims':[claim_r2],'relations':[{'id':'relation-a','subjectId':'claim-a','predicate':'contradicts','objectId':'claim-b','evidenceIds':[],'authorId':'actor-a','createdAtMs':'3'}],'revisions':[{'revision':'1','change':'Recorded','authorId':'actor-a','atMs':'1','lifecycle':'Active','writeId':'write-a','value':'A retained fact'}],'scopeRevision':'4'}
case('r2-result-knowledge.read','operation-result.r2',{'kind':'knowledge.read','value':bundle_r2})
for name in ['knowledge.record','knowledge.revise','knowledge.verify','knowledge.challenge','knowledge.promote','knowledge.diagnostics']:
 case('r2-result-'+name,'operation-result.r2',result(name,OPS[name]['result']))
for name in ['knowledge.subgraph','knowledge.entity_bundle','knowledge.entity_graph','knowledge.claim_bundle','knowledge.expand_frontier','knowledge.query']:
 case('r2-result-'+name,'operation-result.r2',{'kind':name,'value':bundle_r2})
case('reject-r1-result-knowledge.claim-lesson','operation-result',{'kind':'knowledge.search','value':{'items':[claim_r2],'hasMore':False}},False,False)
case('reject-r2-result-knowledge.unknown-rule-state','operation-result.r2',{'kind':'knowledge.search','value':{'items':[{**claim_r2,'lesson':{**lesson_record,'ruleState':'Approved'}}],'hasMore':False}},False,False)
# Schema revision 2 (DW-30 review): a receipt of a bulk write carries its totals and a cursor
# that write_status continues, so a write past 128 IDs is named completely.
receipt_r2={**sample('KnowledgeWriteReceipt'),'entityCount':'300','claimCount':'10000','nextCursor':'cursor-a'}
for name in ['knowledge.relate','knowledge.tag','knowledge.retract','knowledge.scope','knowledge.import_user_data','dreaming.revert']:
 case('r2-input-'+name,'domain-request.r2',command_at(name))
case('r2-input-knowledge.write_status','domain-request.r2',domain('knowledge.write_status'))
case('r2-input-knowledge.write_status-cursor','domain-request.r2',domain('knowledge.write_status',cursor='cursor-a'))
case('reject-r1-knowledge.write_status-cursor','domain-request',domain('knowledge.write_status',None,cursor='cursor-a'),False,False)
for name in ['knowledge.record','knowledge.revise','knowledge.relate','knowledge.tag','knowledge.verify','knowledge.retract','knowledge.scope','knowledge.write_status','knowledge.import_user_data','knowledge.promote','knowledge.challenge','dreaming.revert']:
 case('r2-result-'+name+'-totals','operation-result.r2',{'kind':name,'value':receipt_r2})
case('reject-r1-result-knowledge.receipt-totals','operation-result',{'kind':'knowledge.record','value':receipt_r2},False,False)
case('reject-r2-result-knowledge.receipt-negative-total','operation-result.r2',{'kind':'knowledge.record','value':{**receipt_r2,'claimCount':'-1'}},False,False)
# Schema revision 2 (feature readiness, AGENT-12/18-20): every operation returning a work record
# negotiates revision 2, whose WorkRecord carries the feature's readiness assessment; features.edit
# records an assessment of the active or pending plan, or closes one finding.
WORK_R2=['features.list','features.get','features.create','features.edit_plan','features.dependencies','features.edit','issues.list','issues.get','issues.create','issues.edit','tasks.list','tasks.get','tasks.create','tasks.edit','tasks.move','tasks.assign','tasks.dependency_links','tasks.acceptance_evidence','tasks.sync_plan','tasks.set_feature']
for name in WORK_R2:
 case('r2-input-'+name,'domain-request.r2',domain(name) if OPS[name]['mode']=='Query' else command_at(name))
finding={'id':'F1','disposition':'NeedsUserDecision','blocking':True,'prerequisite':False,'state':'Open','requirementIds':['E1'],'scopeKey':'E1','affectedWorkIds':['task-a'],'summary':'processor unknown','missing':'which payment processor','consequence':'refunds cannot be verified','attempts':['read the repository conventions'],'insufficiency':'a product choice','closureCondition':'the processor is named','evidence':[],'question':'Stripe or Adyen?','recommendation':'Stripe','closureEvidence':[]}
assess={'kind':'Assess','planRevision':'2','planDigest':'b'*64,'summary':'assessed','findings':[finding]}
edit=command_at('features.edit')
edit['body']['changes']={'readiness':assess}
case('r2-input-features.edit-assess','domain-request.r2',edit)
close=command_at('features.edit')
close['body']['changes']={'readiness':{'kind':'CloseFinding','expectedAssessmentRevision':'1','findingId':'F1','note':'the user chose Stripe','evidence':[ART]}}
case('r2-input-features.edit-close-finding','domain-request.r2',close)
evidence_edit=command_at('features.edit')
evidence_edit['body']['changes']={'acceptanceEvidence':[{'id':'A1','text':'works','evidenceIds':['link-a'],'state':'Met'}]}
case('r2-input-features.edit-acceptance-evidence','domain-request.r2',evidence_edit)
r1evidence=command_at('features.edit',None)
r1evidence['body']['changes']={'acceptanceEvidence':[{'id':'A1','text':'works','evidenceIds':[],'state':'Met'}]}
case('reject-r1-features.edit-acceptance-evidence','domain-request',r1evidence,False,False)
r1edit=command_at('features.edit',None)
r1edit['body']['changes']={'readiness':assess}
case('reject-r1-features.edit-readiness','domain-request',r1edit,False,False)
for op,ids in (('tasks.prioritize','orderedTaskIds'),('features.prioritize','orderedWorkIds'),('issues.prioritize','orderedWorkIds')):
 placed=command_at(op)
 placed['body'].pop(ids,None)
 placed['body']['placement']={'workId':'work-b','anchorId':'work-a','side':'Before'}
 case('r2-input-'+op+'-placement','domain-request.r2',placed)
 both=command_at(op)
 both['body'][ids]=['work-a']
 both['body']['placement']={'workId':'work-b','anchorId':'work-a','side':'After'}
 case('reject-r2-'+op+'-ordered-and-placement','domain-request.r2',both,False,False)
 r1placed=command_at(op,None)
 r1placed['body'].pop(ids,None)
 r1placed['body']['placement']={'workId':'work-b','anchorId':'work-a','side':'Before'}
 case('reject-r1-'+op+'-placement','domain-request',r1placed,False,False)
 case('r2-result-'+op,'operation-result.r2',{'kind':op,'value':{'id':'project-a','revision':'2','changed':True}})
bad=copy.deepcopy(edit);bad['body']['changes']['readiness']['findings'][0]['disposition']='Maybe'
case('reject-r2-readiness-unknown-disposition','domain-request.r2',bad,False,False)
readiness={'id':'assessment-a','revision':'1','planRevision':'2','planDigest':'b'*64,'reviewedPending':False,'freshness':'Stale','staleScopeKeys':['E1'],'ready':False,'summary':'assessed','findings':[finding],'assessedBy':'actor-a','assessedAtMs':'1793570000000'}
feature_r2={**copy.deepcopy(POS['result-features.get']['value']),'readiness':readiness,'queueRevision':'3','workflowRevision':'1','acceptanceTests':[]}
case('r2-result-features.get','operation-result.r2',{'kind':'features.get','value':feature_r2})
case('r2-result-features.get-unassessed','operation-result.r2',{'kind':'features.get','value':copy.deepcopy(POS['result-features.get']['value'])})
case('r2-result-features.list','operation-result.r2',{'kind':'features.list','value':{'items':[feature_r2],'hasMore':False}})
def work_r2(v):
 v=copy.deepcopy(v)
 if 'items' in v:
  v['items']=[{**x,'queueRevision':'3','workflowRevision':'1'} for x in v['items']]
  return v
 return {**v,'queueRevision':'3','workflowRevision':'1'}
for name in WORK_R2:
 if name in ('features.get','features.list'):continue
 case('r2-result-'+name,'operation-result.r2',{'kind':name,'value':work_r2(POS['result-'+name]['value'])})
case('reject-r1-result-readiness','operation-result',{'kind':'features.get','value':feature_r2},False,False)
case('reject-r2-result-readiness-freshness','operation-result.r2',{'kind':'features.get','value':{**feature_r2,'readiness':{**readiness,'freshness':'Fresh'}}},False,False)
# Schema revision 2 (provider connections, DW-18): the connection's endpoint, lifecycle, health,
# discovery and sign-in challenge; a catalog model's context window and serving connection.
conn_r2={**sample('ConnectionRecord'),'endpoint':'https://api.example.invalid','lifecycle':'Authorizing','stateReason':'Waiting for the device code','credentialRevision':'2','healthy':True,'checkedAtMs':'10','discoveredAtMs':'9','discoveredModelCount':'1','discoveredModelIds':['gpt-6-luna'],'accessExpiresAtMs':'99','signIn':{'flowId':'flow-a','method':'DeviceCode','userCode':'ABCD-EFGH','verificationUrl':'https://auth.example.invalid/codex/device','expiresAtMs':'100'}}
case('r2-result-router.connections','operation-result.r2',{'kind':'router.connections','value':{'items':[conn_r2],'hasMore':False}})
case('r2-result-router.connections-plain','operation-result.r2',{'kind':'router.connections','value':{'items':[sample('ConnectionRecord')],'hasMore':False}})
case('reject-r1-result-connections-lifecycle','operation-result',{'kind':'router.connections','value':{'items':[conn_r2],'hasMore':False}},False,False)
case('reject-r2-result-connections-unknown-lifecycle','operation-result.r2',{'kind':'router.connections','value':{'items':[{**conn_r2,'lifecycle':'Pending'}],'hasMore':False}},False,False)
case('reject-r2-result-connections-sign-in-method','operation-result.r2',{'kind':'router.connections','value':{'items':[{**conn_r2,'signIn':{**conn_r2['signIn'],'method':'Password'}}],'hasMore':False}},False,False)
model_r2={**sample('RouteModel'),'contextTokens':'1000000','connectionId':'conn-a'}
case('r2-result-router.catalog','operation-result.r2',{'kind':'router.catalog','value':{'items':[model_r2],'hasMore':False}})
case('reject-r1-result-catalog-context','operation-result',{'kind':'router.catalog','value':{'items':[model_r2],'hasMore':False}},False,False)
case('reject-r2-result-catalog-zero-context','operation-result.r2',{'kind':'router.catalog','value':{'items':[{**model_r2,'contextTokens':'0'}],'hasMore':False}},False,False)
case('r2-input-router.configure','domain-request.r2',command_at('router.configure',action={'kind':'Model','model':model_r2}))
case('r2-input-router.configure-plain','domain-request.r2',command_at('router.configure'))
case('reject-r1-configure-model-context','domain-request',command_at('router.configure',None,action={'kind':'Model','model':model_r2}),False,False)
case('r2-input-router.connections','domain-request.r2',domain('router.connections'))
case('r2-input-router.catalog','domain-request.r2',domain('router.catalog'))
# Revision 3 (DW-108) is query-only: immutable configured Model inputs stay unchanged.
latest_alias={**model_r2,'id':'astra-latest','displayName':'Astra latest','upstreamModelId':'astra-latest','latestFamily':'astra','resolvesToModelIds':['astra-6-1-a','astra-6-1-b'],'available':True,'availabilityReason':'Listed'}
case('r3-input-router.catalog','domain-request.r3',domain('router.catalog',3))
case('r3-result-router.catalog','operation-result.r3',{'kind':'router.catalog','value':{'items':[latest_alias],'hasMore':False}})
case('r3-result-catalog-unavailable','operation-result.r3',{'kind':'router.catalog','value':{'items':[{**latest_alias,'resolvesToModelIds':[],'available':False,'availabilityReason':'MissingFromInventory'}],'hasMore':False}})
unknown_alias={k:v for k,v in latest_alias.items() if k!='available'};unknown_alias.update(resolvesToModelIds=[],availabilityReason='InventoryUnknown')
case('r3-result-catalog-unknown','operation-result.r3',{'kind':'router.catalog','value':{'items':[unknown_alias],'hasMore':False}})
case('reject-r2-result-catalog-latest','operation-result.r2',{'kind':'router.catalog','value':{'items':[latest_alias],'hasMore':False}},False,False)
case('reject-r1-result-catalog-latest','operation-result',{'kind':'router.catalog','value':{'items':[latest_alias],'hasMore':False}},False,False)
case('reject-r3-result-catalog-null-availability','operation-result.r3',{'kind':'router.catalog','value':{'items':[{**latest_alias,'available':None}],'hasMore':False}},False,False)
# Revision 4 adds each row's offered efforts, query-only like revision 3.
offered_row={**latest_alias,'offeredEfforts':['Low','High']}
decision_policy={'poolMember':True,'maxInputBytes':'65536','maxQuestionCount':'4','maxBatchBytes':'65536'}
decision_model={**sample('DecisionModel'),'enabled':True,'questionTypes':['choice'],'decisionPolicy':decision_policy}
case('r4-input-router.configure-decision-model','domain-request.r4',command_at('router.configure',4,action={'kind':'DecisionModel','model':decision_model}))
case('r4-input-router.decision_models','domain-request.r4',domain('router.decision_models',4))
case('r4-result-router.decision_models','operation-result.r4',{'kind':'router.decision_models','value':{'items':[{**decision_model,'available':True}],'hasMore':False}})
case('r4-input-router.catalog','domain-request.r3',domain('router.catalog',4))
case('r4-result-router.catalog','operation-result.r4',{'kind':'router.catalog','value':{'items':[offered_row],'hasMore':False}})
case('r4-result-catalog-nothing-offered','operation-result.r4',{'kind':'router.catalog','value':{'items':[{**offered_row,'offeredEfforts':[]}],'hasMore':False}})
case('reject-r3-result-catalog-offered-efforts','operation-result.r3',{'kind':'router.catalog','value':{'items':[offered_row],'hasMore':False}},False,False)
case('reject-r4-result-catalog-unknown-effort','operation-result.r4',{'kind':'router.catalog','value':{'items':[{**offered_row,'offeredEfforts':['Ludicrous']}],'hasMore':False}},False,False)
case('reject-configure-catalog-facts','domain-request.r2',command_at('router.configure',action={'kind':'Model','model':latest_alias}),False,False)

case('r2-result-router.configure','operation-result.r2',{'kind':'router.configure','value':sample('MutationSummary')})
# Revision 2 (DW-18): connection enable/disable and OpenRouter constraints.
or_constraints={'allowedModels':['anthropic/*'],'excludedModels':['openai/gpt-4o'],'costTier':'low','provider':{'order':['anthropic'],'allowFallbacks':False,'requireParameters':True,'dataCollection':'deny','zdr':True,'enforceDistillableText':True,'only':['anthropic'],'ignore':['deepinfra'],'quantizations':['fp8','bf16'],'sort':{'by':'price','partition':'none'},'preferredMinThroughput':{'p50':50.0},'preferredMaxLatency':{'p90':2.5},'maxPrice':{'prompt':'3','completion':'15','request':'0.01','image':'0.002'}}}
or_connection={'kind':'Connection','connectionId':'or','name':'OpenRouter','profile':'OpenRouterChat','endpoint':'https://openrouter.ai/api/v1','enabled':False,'openRouter':or_constraints}
case('r2-input-router.configure-connection-constraints','domain-request.r2',command_at('router.configure',action=or_connection))
case('reject-r1-configure-connection-enabled','domain-request',command_at('router.configure',None,action=or_connection),False,False)
case('reject-r2-configure-unknown-data-collection','domain-request.r2',command_at('router.configure',action={**or_connection,'openRouter':{**or_constraints,'provider':{'dataCollection':'maybe'}}}),False,False)
case('reject-r2-configure-negative-max-price','domain-request.r2',command_at('router.configure',action={**or_connection,'openRouter':{**or_constraints,'provider':{'maxPrice':{'prompt':'-1'}}}}),False,False)
case('reject-r2-configure-null-enabled','domain-request.r2',command_at('router.configure',action={**or_connection,'enabled':None}),False,False)
case('r2-result-router.connections-constraints','operation-result.r2',{'kind':'router.connections','value':{'items':[{**conn_r2,'enabled':False,'openRouter':or_constraints}],'hasMore':False}})
case('reject-r1-result-connections-enabled','operation-result',{'kind':'router.connections','value':{'items':[{**sample('ConnectionRecord'),'enabled':True}],'hasMore':False}},False,False)
# Schema revision 2 (jobs): scope, next/last run, status, hold and authorization on records;
# status, trigger, occurrence instant, times, reason, preserved hold, cancellation, resumptions,
# session, linked roots and the overlapped run on runs; paged run history and run usage on
# inspection.
for name in ['jobs.list']:
 case('r2-input-'+name,'domain-request.r2',domain(name))
for name in ['jobs.create','jobs.edit','jobs.enable','jobs.disable','jobs.delete','jobs.run_now','jobs.cancel']:
 case('r2-input-'+name,'domain-request.r2',command_at(name))
case('r2-input-jobs.inspect','domain-request.r2',domain('jobs.inspect',runId='run-a',history={'limit':20,'cursor':'cursor-a'},usage={'limit':50}))
case('r2-input-jobs.inspect-plain','domain-request.r2',domain('jobs.inspect'))
case('reject-r1-inspect-history','domain-request',domain('jobs.inspect',None,history={'limit':20}),False,False)
case('reject-r2-inspect-null-history','domain-request.r2',domain('jobs.inspect',history=None),False,False)
case('reject-r2-inspect-history-over-limit','domain-request.r2',domain('jobs.inspect',history={'limit':501}),False,False)
calendar={'kind':'Calendar','expression':'30 2 * * *','timezone':'America/New_York'}
job_r2={**sample('JobRecord'),'schedule':calendar,'enabled':True,'scope':{'kind':'Project','projectId':'project-a'},'nextRunAtMs':'1793570000000','lastRunStartedAtMs':'1793560000000','lastRunFinishedAtMs':'1793560060000','lastRunStatus':'Succeeded','activeRunId':'run-b','hold':'ReactivationRequired','authorized':True,'createdAtMs':'1','updatedAtMs':'2'}
run_r2={**sample('JobRun'),'status':'Skipped','trigger':'Scheduled','occurrenceAtMs':'1793570000000','finishedAtMs':'1793570000000','reason':'The previous run is still active','skippedForRunId':'run-b','resumptions':'0','cancelRequested':False,'linkedRootIds':['root-a'],'sessionId':'session-a','hold':'ApprovalWait'}
for name in ['jobs.create','jobs.edit','jobs.enable','jobs.disable','jobs.delete']:
 case('r2-result-'+name,'operation-result.r2',{'kind':name,'value':job_r2})
case('r2-result-jobs.delete-tombstone','operation-result.r2',{'kind':'jobs.delete','value':{**job_r2,'enabled':False,'deletedAtMs':'3'}})
for name in ['jobs.run_now','jobs.cancel']:
 case('r2-result-'+name,'operation-result.r2',{'kind':name,'value':run_r2})
case('r2-result-jobs.list','operation-result.r2',{'kind':'jobs.list','value':{'items':[job_r2,sample('JobRecord')],'hasMore':False}})
case('r2-result-jobs.inspect','operation-result.r2',{'kind':'jobs.inspect','value':{'job':job_r2,'run':run_r2,'runs':[run_r2,sample('JobRun')],'runsNextCursor':'cursor-a'}})
case('reject-r1-result-job-next-run','operation-result',{'kind':'jobs.enable','value':job_r2},False,False)
case('reject-r1-result-run-status','operation-result',{'kind':'jobs.run_now','value':run_r2},False,False)
case('reject-r1-result-inspection-runs','operation-result',{'kind':'jobs.inspect','value':{'job':sample('JobRecord'),'runs':[]}},False,False)
case('reject-r2-result-run-unknown-status','operation-result.r2',{'kind':'jobs.run_now','value':{**run_r2,'status':'Missed'}},False,False)
case('reject-r2-result-job-unknown-hold','operation-result.r2',{'kind':'jobs.enable','value':{**job_r2,'hold':'Paused'}},False,False)
case('reject-r2-result-run-unknown-trigger','operation-result.r2',{'kind':'jobs.cancel','value':{**run_r2,'trigger':'Catchup'}},False,False)
# Schema revision 2 (web tools): untrusted results with their provider, and a fetched document's
# trust, final 2xx status, 3xx redirect chain and the digest/length of the bytes received.
case('r2-input-web.search','domain-request.r2',domain('web.search'))
case('r2-input-web.fetch','domain-request.r2',domain('web.fetch'))
web_result_r2={**sample('WebResult'),'trust':'Untrusted','providerId':'brave'}
case('r2-result-web.search','operation-result.r2',{'kind':'web.search','value':{'items':[web_result_r2],'hasMore':True,'nextCursor':'cursor-a'}})
case('reject-r1-result-web-result-trust','operation-result',{'kind':'web.search','value':{'items':[web_result_r2],'hasMore':False}},False,False)
web_doc_r2={**sample('WebDocument'),'trust':'Untrusted','status':200,'redirects':[{'url':'https://fixture.invalid/old','status':301},{'url':'https://fixture.invalid/moved','status':308}],'sourceSha256':'a'*64,'sourceByteLength':'4096'}
case('r2-result-web.fetch','operation-result.r2',{'kind':'web.fetch','value':web_doc_r2})
case('r2-result-web.fetch-plain','operation-result.r2',{'kind':'web.fetch','value':sample('WebDocument')})
case('reject-r1-result-web-document-provenance','operation-result',{'kind':'web.fetch','value':web_doc_r2},False,False)
case('reject-r2-result-web-document-not-2xx','operation-result.r2',{'kind':'web.fetch','value':{**web_doc_r2,'status':404}},False,True)
case('reject-r2-result-web-redirect-not-3xx','operation-result.r2',{'kind':'web.fetch','value':{**web_doc_r2,'redirects':[{'url':'https://fixture.invalid/old','status':200}]}},False,True)
case('reject-r2-result-web-document-unknown-trust','operation-result.r2',{'kind':'web.fetch','value':{**web_doc_r2,'trust':'Verified'}},False,False)
# Schema revision 2 (indexing): a ref-only overlay (a branch, tag or full commit instead of a
# worktree), indexing.status of one overlay, and indexing.runs filtered by run state and kind.
refresh=recorded('index-RefreshOverlay')
def ref_overlay(revision=2,ref='factory/feature-x',worktree=DELETE):
 obj=copy.deepcopy(refresh)
 if revision is not None:obj['schemaRevision']=revision
 if worktree is DELETE:obj['command'].pop('worktreeId')
 else:obj['command']['worktreeId']=worktree
 if ref is not DELETE:obj['command']['ref']=ref
 return obj
case('r2-input-indexing.refresh_overlay-ref','index-command-request.r2',ref_overlay())
case('r2-input-indexing.refresh_overlay-tag','index-command-request.r2',ref_overlay(ref='refs/tags/v1.2.0'))
case('r2-input-indexing.refresh_overlay-sha','index-command-request.r2',ref_overlay(ref=oid))
case('r2-input-indexing.refresh_overlay-worktree','index-command-request.r2',ref_overlay(ref=DELETE,worktree='work-a'))
case('r1-input-indexing.refresh_overlay-explicit','index-command-request',ref_overlay(1,DELETE,'work-a'))
case('reject-r1-refresh-overlay-ref','index-command-request',ref_overlay(None),False,False)
case('reject-r1-explicit-refresh-overlay-ref','index-command-request',ref_overlay(1),False,False)
case('reject-r2-refresh-overlay-not-negotiated','index-command-request.r2',ref_overlay(None),False,False)
case('reject-r2-refresh-overlay-worktree-and-ref','index-command-request.r2',ref_overlay(worktree='work-a'),False,False)
case('reject-r2-refresh-overlay-no-source','index-command-request.r2',ref_overlay(ref=DELETE),False,False)
case('reject-r2-refresh-overlay-null-ref','index-command-request.r2',ref_overlay(ref=None),False,False)
case('reject-r2-refresh-overlay-empty-ref','index-command-request.r2',ref_overlay(ref=''),False,False)
# Option and revision spellings fit the length bound; the typed reader refuses them.
for i,bad in enumerate(['--upload-pack=touch','main~1','topic^{tree}','HEAD@{1}','a..b','topic.lock','.hidden/x','x y','a\\b','topic/','@']):
 case(f'reject-r2-refresh-overlay-ref-syntax-{i}','index-command-request.r2',ref_overlay(ref=bad),False,True)
def overlay_target(revision=2,**kw):
 obj=domain('indexing.status',revision,**kw);obj['body'].pop('repositoryId');return obj
case('r2-input-indexing.status-overlay','domain-request.r2',overlay_target(overlayId='overlay-a'))
case('reject-r1-status-overlay','domain-request',overlay_target(None,overlayId='overlay-a'),False,False)
case('reject-r2-status-repository-and-overlay','domain-request.r2',domain('indexing.status',overlayId='overlay-a'),False,False)
case('reject-r2-status-no-target','domain-request.r2',overlay_target(),False,False)
case('reject-r2-status-null-overlay','domain-request.r2',overlay_target(overlayId=None),False,False)
ref_status={**{k:v for k,v in overlay.items() if k not in ('worktreeId','captureDigest')},'overlayId':'overlay-b','headRef':'refs/heads/factory/feature-x'}
case('r2-result-indexing.status-ref-overlay','operation-result.r2',{'kind':'indexing.status','value':{**status_r2,'overlays':[ref_status]}})
case('r2-input-indexing.runs','domain-request.r2',domain('indexing.runs'))
case('r2-input-indexing.runs-filters','domain-request.r2',domain('indexing.runs',states=['Queued','Failed'],kinds=['Overlay','Reindex']))
case('reject-r1-runs-states','domain-request',domain('indexing.runs',None,states=['Queued']),False,False)
case('reject-r1-explicit-runs-kinds','domain-request',domain('indexing.runs',1,kinds=['Index']),False,False)
case('reject-r2-runs-unknown-state','domain-request.r2',domain('indexing.runs',states=['Paused']),False,False)
case('reject-r2-runs-unknown-kind','domain-request.r2',domain('indexing.runs',kinds=['BranchOverlay']),False,False)
case('reject-r2-runs-empty-states','domain-request.r2',domain('indexing.runs',states=[]),False,False)
case('reject-r2-runs-null-kinds','domain-request.r2',domain('indexing.runs',kinds=None),False,False)
case('reject-r2-runs-duplicate-states','domain-request.r2',domain('indexing.runs',states=['Queued','Queued']),False,True)
# Their results are unchanged at revision 2.
case('r2-result-indexing.refresh_overlay','operation-result.r2',{'kind':'indexing.refresh_overlay','value':sample('IndexRunRecord')})
case('r2-result-indexing.runs','operation-result.r2',{'kind':'indexing.runs','value':{'items':[sample('IndexRunRecord')],'hasMore':True,'nextCursor':'cursor-a'}})
# Revision 3 preserves earlier contracts and exposes disputes on every claim.
for name in ['knowledge.search','knowledge.read','knowledge.subgraph','knowledge.entity_bundle',
             'knowledge.entity_graph','knowledge.claim_bundle','knowledge.expand_frontier',
             'knowledge.query','knowledge.tagged_lessons']:
 case('r3-input-'+name,'domain-request.r3',domain(name,revision=3))
for label in ['test-run.json',' résumé source ','長'*256]:
 tag=str(len(label))+'-'+str(len(CASES))
 preview=domain('knowledge.diagnostics',revision=3,sourceLabel=label)
 cleanup=command_at('knowledge.delete_by_source',revision=3,sourceLabel=label)
 cleanup['body'].pop('sourceId',None)
 case('r3-preview-source-'+tag,'domain-request.r3',preview)
 case('r3-delete-source-'+tag,'domain-request.r3',cleanup)
case('reject-r2-source-label','domain-request.r2',domain('knowledge.diagnostics',sourceLabel='test.json'),False,False)
both=command_at('knowledge.delete_by_source',revision=3,sourceId='source-a',sourceLabel='source.json')
case('reject-r3-two-source-selectors','domain-request.r3',both,False,False)
claim3={**sample('KnowledgeClaim'),'challenges':[{**sample('LessonChallenge'),'reason':'A disputed fact','evidenceIds':['evidence-a']}]}
case('r3-result-nonlesson-challenge','operation-result.r3',{'kind':'knowledge.search','value':{'items':[claim3],'hasMore':False}})
case('reject-r2-independent-challenges','operation-result.r2',{'kind':'knowledge.search','value':{'items':[claim3],'hasMore':False}},False,False)
for name in ['knowledge.search','knowledge.read','knowledge.diagnostics','knowledge.delete_by_source',
             'knowledge.subgraph','knowledge.entity_bundle','knowledge.entity_graph','knowledge.claim_bundle',
             'knowledge.expand_frontier','knowledge.query','knowledge.tagged_lessons']:
 case('r3-result-'+name,'operation-result.r3',result(name,OPS[name]['result']))
# The shared r3 result document also binds the existing artifact r3 operations.
for name in ['artifacts.save','artifacts.list']:
 case('r3-result-'+name,'operation-result.r3',result(name,LEGACY_RESULTS[name]))
# Native Git associations and browser repository provenance (additive revisions).
case('r3-input-history.git_links','domain-request.r3',domain('history.git_links',revision=3))
association={**sample('AttributedGitLink'),'worktreePath':'/owned/task-a','worktreeRemoved':True,'agentSessionId':'session-a','repositoryUrl':'https://github.com/owner/repo'}
case('r3-result-history.git_links','operation-result.r3',{'kind':'history.git_links','value':{'items':[association],'hasMore':False,'checkpoint':'checkpoint-a'}})
case('reject-r2-git-path','operation-result.r2',{'kind':'history.git_links','value':{'items':[association],'hasMore':False,'checkpoint':'checkpoint-a'}},False,False)
source={**sample('TestedRepositoryRevision'),'dirty':True,'repositoryUrl':'https://github.com/owner/repo'}
for revision in [2,3]:
 for name in ['browser.sessions','browser.inspect','browser.navigate','browser.input','browser.upload','browser.screenshot','browser.console','browser.network']:
  definition=OPS[name]
  modes=[definition['mode']] if definition['mode']!='Hybrid' else ['Query','Command']
  for mode in modes:
   frame=request(name,mode);frame['schemaRevision']=revision
   case(f'r{revision}-input-{name}-{mode}',f'domain-request.r{revision}',frame)
  output=result(name,definition['result'])
  if revision==3:
   if name=='browser.sessions':output['value']['items']=[{**sample('BrowserSession'),'testedRepository':source}]
   elif name in ['browser.input','browser.upload']:output['value']['testedRepository']=source
   elif name in ['browser.console','browser.network']:output['value']['items']=[{**sample('BrowserObservation'),'testedRepository':source}]
  case(f'r{revision}-result-{name}',f'operation-result.r{revision}',output)
old_source={'kind':'browser.sessions','value':{'items':[{**sample('BrowserSession'),'testedRepository':source}],'hasMore':False}}
case('reject-r2-browser-source','operation-result.r2',old_source,False,False)
case('reject-null-browser-source','operation-result.r3',{'kind':'browser.sessions','value':{'items':[{**sample('BrowserSession'),'testedRepository':None}],'hasMore':False}},False,False)
forged=request('browser.sessions','Command');forged['schemaRevision']=3;forged['body']['testedRepository']=source
case('reject-model-supplied-browser-source','domain-request.r3',forged,False,False)
pr={'protocol':'1.0-draft.1','schemaRevision':2,'requestKey':'group-pr','command':{'kind':'OpenPullRequest','repositoryId':'repo-a','headRef':'refs/heads/task-a','baseRef':'refs/heads/feature-a','expectedHead':BASE['GitOid'],'description':ART,'coveredWorkIds':['task-a','task-b']}}
case('r2-input-git.pull_request','git-command-request.r2',pr)
case('r16-input-git.pull_request','git-command-request.r16',{**pr,'schemaRevision':16})
case('r2-result-git.pull_request','operation-result.r2',result('git.pull_request',LEGACY_RESULTS['git.pull_request']))
publication={'protocol':'1.0-draft.1','schemaRevision':16,'requestKey':'feature-task-publication','command':{
 'kind':'Push','worktreeId':'feature-tree','remoteId':'origin','targetRef':'refs/heads/feature/fixture',
 'expectedHead':{'format':'Sha1','hex':'b'*40},'expectedRemote':BASE['GitOid'],'mode':'Normal',
 'taskIntegration':{'taskId':'task-a','expectedTaskRevision':'1','taskWorktreeId':'task-tree',
  'reviewId':'review-once','reviewedBase':BASE['GitOid'],'reviewedHead':{'format':'Sha1','hex':'c'*40},
  'taskHead':{'format':'Sha1','hex':'c'*40},'predecessor':BASE['GitOid'],'verification':ART,
  'focusedChecks':['feature-candidate-tests']}}}
case('r16-input-git.push-task-integration','git-command-request.r16',publication)
bad_publication=copy.deepcopy(publication);bad_publication['command']['taskIntegration']['predecessor']={'format':'Sha1','hex':'a'*40}
if bad_publication['command']['taskIntegration']['predecessor']==publication['command']['expectedRemote']:
 bad_publication['command']['taskIntegration']['predecessor']['hex']='d'*40
case('reject-task-integration-with-different-predecessor','git-command-request.r16',bad_publication,False,True)
legacy_publication=copy.deepcopy(publication);legacy_publication.pop('schemaRevision')
case('reject-r1-task-integration-evidence','git-command-request',legacy_publication,False,False)
final_barrier={'protocol':'1.0-draft.1','deliveryId':'delivery-a','rootId':'feature-a','kind':'Feature','revision':'1',
 'approvedScopeDigest':'a'*64,'repositories':[{'repositoryId':'repo-a','pullRequestId':'pull-a','baseRef':'refs/heads/main',
 'expectedHead':BASE['GitOid'],'observedBase':{'format':'Sha1','hex':'b'*40},'reviewSource':'InAppIndependent',
 'mergeMethod':'MergeCommit','evidence':ART,'policyRevision':'1'}],'dependencies':[]}
final_delivery={'protocol':'1.0-draft.1','schemaRevision':17,'requestKey':'verified-final-delivery','command':{
 'kind':'Integrate','deliveryId':'delivery-a','expectedBarrierRevision':'1','repositoryId':'repo-a',
 'expectedHead':BASE['GitOid'],'barrier':final_barrier}}
case('r17-input-git.integrate-with-barrier','git-command-request.r17',final_delivery)
wrong_barrier=copy.deepcopy(final_delivery);wrong_barrier['command']['barrier']['deliveryId']='other-delivery'
case('reject-final-merge-with-different-barrier','git-command-request.r17',wrong_barrier,False,True)
legacy_delivery=copy.deepcopy(final_delivery);legacy_delivery.pop('schemaRevision')
case('reject-r1-final-delivery-barrier','git-command-request',legacy_delivery,False,False)
bad=copy.deepcopy(pr);bad['command']['coveredWorkIds']=None
case('reject-null-group-pr','git-command-request.r2',bad,False,False)
bad=copy.deepcopy(pr);bad['schemaRevision']=1
case('reject-r1-group-pr','git-command-request',bad,False,False)
for label,ids,schema in [('duplicate',['task-a','task-a'],True),('empty',[],False),('too-many',['task-'+str(i) for i in range(257)],False)]:
 bad=copy.deepcopy(pr);bad['command']['coveredWorkIds']=ids
 case('reject-group-pr-'+label,'git-command-request.r2',bad,False,schema)
saved=copy.deepcopy(POS['r3-save-workspace']);saved['schemaRevision']=4
case('r4-input-artifacts.save','artifact-command-request.r3',saved)
case('r4-result-artifacts.save','operation-result.r4',result('artifacts.save',LEGACY_RESULTS['artifacts.save']))
# Artifact provenance uses revision 4; existing workspace-list revision 3 stays unchanged.
for kind in ['Read','List']:
 query={'kind':kind,'artifactId':'artifact-a','versionId':'version-a'} if kind=='Read' else {'kind':'List','workspace':True}
 case('r4-input-artifacts.'+kind.lower(),'artifact-query-request.r3',{'protocol':'1.0-draft.1','schemaRevision':4,'queryId':'query-a','query':query,'limit':20})
record={**sample('ArtifactRecord'),'testedRepository':source}
case('r4-result-artifacts.list','operation-result.r4',{'kind':'artifacts.list','value':{'items':[record],'hasMore':False}})
case('reject-r3-artifact-source','operation-result.r3',{'kind':'artifacts.list','value':{'items':[record],'hasMore':False}},False,False)
for kind in ['Text','Binary']:
 value={'kind':'Text','artifact':ART,'firstByte':'0','nextByte':'7','content':'fixture','truncated':True} if kind=='Text' else {'kind':'Binary','artifact':ART,'streamId':'stream-a','firstByte':'0','byteLength':'8','expiresAtMs':'1000'}
 value['testedRepository']=source
 case('r4-result-artifacts.read-'+kind,'operation-result.r4',{'kind':'artifacts.read','value':value})
 case('reject-r3-artifact-read-source-'+kind,'operation-result.r3',{'kind':'artifacts.read','value':value},False,False)
# DW-181 revision 19: the artifact, reference and live-version identities tag and delete expect.
current={**record,'revision':'3','referenceRevision':'2','versionsDigest':'c'*64}
for name in ['artifacts.save','artifacts.list']:
 value=current if name=='artifacts.save' else {'items':[current],'hasMore':False}
 case('r19-result-'+name,'operation-result.r19',{'kind':name,'value':value})
 case('reject-r4-result-'+name+'-revisions','operation-result.r4',{'kind':name,'value':value},False,False)
saved19=copy.deepcopy(POS['r3-save-workspace']);saved19['schemaRevision']=19
case('r19-input-artifacts.save','artifact-command-request.r3',saved19)
case('r19-input-artifacts.list','artifact-query-request.r3',{'protocol':'1.0-draft.1','schemaRevision':19,'queryId':'query-a','query':{'kind':'List','workspace':True},'limit':20})
# DW-183 revision 21: a project's coordinator and worker assignments.
summary={'assignmentId':'assignment-a','rootId':'root-a','workId':'root-a','roleId':'coordinator','state':'Dispatching','sessionId':'session-a','revision':'2','createdAtMs':'1000'}
worker={**summary,'assignmentId':'assignment-b','workId':'task-a','parentId':'assignment-a','roleId':'worker','sessionId':'session-b'}
case('r21-result-agents.list','operation-result.r21',{'kind':'agents.list','value':{'items':[summary,worker],'nextCursor':'cursor-a'}})
case('reject-r20-result-agents.list','operation-result.r20',{'kind':'agents.list','value':{'items':[summary]}},False,False)
bad={**summary};del bad['sessionId']
case('reject-r21-result-agents.list-without-session','operation-result.r21',{'kind':'agents.list','value':{'items':[bad]}},False,False)
# DW-182 revision 20: the gate, cause and reason of every condition holding a root.
conditions=[{'holdId':'hold-a','gate':'Pause','cause':'HumanPause','rateLimited':False,'reason':'Paused by you'},
 {'holdId':'hold-b','gate':'Hold','cause':'Capacity','rateLimited':True,'reason':'Provider rate limit until 12:00'},
 {'holdId':'drv-a','gate':'Plan','cause':'Approval','rateLimited':False,'reason':'No approved plan covers this work'}]
redirects=[{'instructionId':'instruction-a','stage':'Incorporated','message':'Ship the CLI first','receivedAtMs':'1000','acknowledgedAtMs':'2000','incorporatedAtMs':'3000','outcome':'Plan revised'},{'instructionId':'instruction-b','stage':'Received','message':'Also cover Windows','receivedAtMs':'4000'}]
root20={'root':{'rootId':'root-a','revision':'2','desiredState':'Paused'},'blockers':{'items':[],'hasMore':False},'conditions':conditions,'redirects':redirects}
for name in ['runs.start','runs.pause','runs.continue','runs.inspect']:
 case('r20-result-'+name,'operation-result.r20',{'kind':name,'value':root20})
 case('reject-r1-result-'+name+'-conditions','operation-result',{'kind':name,'value':root20},False,False)
eligibility20={'target':{'kind':'root','id':'root-a'},'purpose':'Resume','eligible':False,'blockers':{'items':[],'hasMore':False},'conditions':conditions}
case('r20-result-runs.eligibility','operation-result.r20',{'kind':'runs.eligibility','value':eligibility20})
case('reject-r1-result-runs.eligibility-conditions','operation-result',{'kind':'runs.eligibility','value':eligibility20},False,False)
bad=copy.deepcopy(eligibility20);bad['conditions'][2]['gate']='Waiting'
badr=copy.deepcopy(root20);badr['redirects'][1]['stage']='Sent'
case('reject-r20-result-unknown-redirect-stage','operation-result.r20',{'kind':'runs.inspect','value':badr},False,False)
case('reject-r20-result-unknown-gate','operation-result.r20',{'kind':'runs.eligibility','value':bad},False,False)
for kind,command in [('runs.start',{'rootId':'root-a','expectedWorkRevision':'1','expectedControlRevision':'1'}),('runs.pause',{'rootId':'root-a','expectedControlRevision':'1'}),('runs.continue',{'rootId':'root-a','expectedControlRevision':'1','coveredHolds':[{'holdId':'hold-a','revision':'1'}]})]:
 case('r20-input-'+kind,'command-request',{'protocol':'1.0-draft.1','schemaRevision':20,'requestKey':'key-'+kind.split('.')[1],'command':{'kind':kind,**command}})
case('r20-input-runs.inspect','query-request',{'protocol':'1.0-draft.1','schemaRevision':20,'queryId':'query-a','query':{'kind':'runs.inspect','rootId':'root-a'}})
case('r20-input-runs.eligibility','query-request',{'protocol':'1.0-draft.1','schemaRevision':20,'queryId':'query-a','query':{'kind':'runs.eligibility','target':{'kind':'root','id':'root-a'},'purpose':'Resume'}})
# DW13/109: metadata is additive; allocation outcomes have an explicit legacy adapter.
status3={**sample('StatusRecord'),'category':'Ready','workflowRevision':'4','affectedWorkDigest':'b'*64,'affectedWorkCount':'2'}
claim3={**sample('AllocationClaimRecord'),'state':'Held','workKind':'Feature','workRevision':'3','projectId':'project-a','rootId':'root-a','ownerSessionId':'session-a','queueRevision':'5'}
work3=sample('WorkRecord');work3['labels']=['native']
selection3={'kind':'Claimed','claim':claim3,'work':work3,'reused':False}
recovery3={'previousOwnerId':'previous-actor','links':[],'unmetAcceptance':[], 'lastActivity':{'eventId':'event-a','sequence':'2','actorId':'previous-actor','occurredAtMs':'1','kind':'WorkEdited','workId':'id-a','payload':{'value':{'title':'Changed title'}}}}
for name in ['workflows.list','workflows.create_status','workflows.rename_status','workflows.order']:
 value={'items':[status3],'hasMore':False} if name in ['workflows.list','workflows.order'] else status3
 case('dw13-r3-status-'+name,'operation-result.r3',{'kind':name,'value':value})
for name in ['next_work.claim_project_queue','next_work.claim_feature_task']:
 request3=request(name,'Command');request3['schemaRevision']=3
 request3['body'].update(repositoryId='repo-a',taskType='Story',label='native',another=True,idempotencyKey='allocation-intent-a')
 case('dw13-r3-full-filter-'+name,'domain-request.r3',request3)
 case('dw13-r3-claimed-'+name,'operation-result.r3',{'kind':name,'value':selection3})
 case('dw13-r3-recovered-'+name,'operation-result.r3',{'kind':name,'value':{'kind':'Recovered','claim':claim3,'work':work3,'reused':False,'recovery':recovery3}})
 case('dw13-r3-reused-'+name,'operation-result.r3',{'kind':name,'value':{**selection3,'reused':True}})
 case('dw13-r3-none-'+name,'operation-result.r3',{'kind':name,'value':{'kind':'NoEligible','reason':'all_candidates_blocked','reused':False,'evidence':{'code':'DependencyBlocked','retry':'AfterBlockerClears','correlationId':'correlation-a','targetKind':'no_eligible_work','blockerIds':[],'diagnosticId':'evidence-a'}}})
 case('dw13-reject-new-outcome-at1-'+name,'operation-result',{'kind':name,'value':selection3},False,False)
 case('dw13-reject-old-claim-at3-'+name,'operation-result.r3',{'kind':name,'value':sample('ClaimRecord')},False,False)
 case('dw13-reject-filters-at1-'+name,'domain-request',{**request3,'schemaRevision':1},False,False)
for name in ['next_work.inspect_claim','next_work.release_claim']:
 case('dw13-r3-claim-'+name,'operation-result.r3',{'kind':name,'value':claim3})
case('dw13-reject-status-metadata-at1','operation-result',{'kind':'workflows.create_status','value':status3},False,False)
queue=request('next_work.inspect_queue','Query')
for revision,entry in [(1,'domain-request'),(2,'domain-request.r2')]:
 case('dw13-reject-queue-before3-'+str(revision),entry,{**queue,'schemaRevision':revision},False,False)
for name in ['tasks.create','issues.create']:
 create=request(name,'Command');create['schemaRevision']=3;create['body'].update(taskType='Bug',labels=['native'])
 case('dw109-r3-create-'+name,'domain-request.r3',create)
 bad=copy.deepcopy(create);bad['body']['labels']=['native','native'];case('dw109-reject-duplicate-'+name,'domain-request.r3',bad,False,True)
 bad=copy.deepcopy(create);bad['body']['labels']=['   '];case('dw109-reject-empty-'+name,'domain-request.r3',bad,False,True)
 case('dw109-reject-old-create-'+name,'domain-request',{**create,'schemaRevision':1},False,False)
for name in ['tasks.edit','issues.edit']:
 edit=request(name,'Command');edit['schemaRevision']=3;edit['body']['changes']={'clearTaskType':True,'labels':[]}
 case('dw109-r3-clear-'+name,'domain-request.r3',edit)
 bad=copy.deepcopy(edit);bad['body']['changes']['taskType']='Story';case('dw109-reject-type-clear-conflict-'+name,'domain-request.r3',bad,False,True)
legacy_receipt=copy.deepcopy(POS['command-recorded-accepted']);legacy_receipt['receipt'].pop('operationId');legacy_receipt['receipt']['decision']={'kind':'Applied','result':{'kind':'next_work.claim_project_queue','value':sample('ClaimRecord')}}
case('dw13-legacy-receipt-unchanged','domain-command-reply',legacy_receipt)
current_receipt=copy.deepcopy(legacy_receipt);current_receipt['receipt']['decision']['result']['value']=selection3
case('dw13-current-receipt','domain-command-reply.r3',current_receipt)
case('dw13-reject-current-in-old-receipt','domain-command-reply',current_receipt,False,False)
transfer=sample('WorkRecord');transfer.update(kind='Task',parentId='feature-b',inheritsRequirementIds=['E2'],previousInheritance={'featureId':'feature-a','requirementIds':['E1']})
case('dw13-origin-qualified-inheritance','operation-result.r3',{'kind':'tasks.get','value':transfer})
case('dw13-reject-previous-inheritance-before3','operation-result.r2',{'kind':'tasks.get','value':transfer},False,False)
# DW14 typed immutable approvals, informational review, and explicit notification mutations.
for variant,payload in [
 ('settings',{'kind':'Settings','entries':[sample('SettingAssignment')]}),
 ('feature-plan',{'kind':'FeaturePlan','proposalId':'plan-a'}),
 ('finding-risk',{'kind':'FindingRisk','featureId':'feature-a','findingId':'finding-a','assessmentRevision':'7'}),
 ('saved-operation',{'kind':'SavedOperation','schemaRevision':'3','input':{'rootId':'root-a','purpose':'Planning'}}),
]:
 frame=request('approvals.propose','Command');frame['schemaRevision']=3;frame['body']['payload']=payload
 case('dw14-propose-'+variant,'domain-request.r3',frame)
 mutate('dw14-payload-before3-'+variant,'dw14-propose-'+variant,['schemaRevision'],1,entry='domain-request')
for key in ['human','humanWitness','approvalToken','resumeGrant','originalActorId']:
 frame=request('approvals.record_human_decision','Command');frame['schemaRevision']=3;frame['body'][key]=True if key=='human' else 'forged'
 case('dw14-reject-authority-'+key,'domain-request.r3',frame,False,False)
mutate('dw14-saved-invalid-revision','dw14-propose-saved-operation',['body','payload','schemaRevision'],'65536',False,True)
mutate('dw14-saved-body-kind','dw14-propose-saved-operation',['body','payload','input','kind'],'roots.start',False,False)
mutate('dw14-saved-body-scalar','dw14-propose-saved-operation',['body','payload','input'],'not a closed object',False,False)
mutate('dw14-saved-zero-revision','dw14-propose-saved-operation',['body','payload','schemaRevision'],'0')
approval=sample('ApprovalViewRecord');approval.update(scope={'kind':'Project','projectId':'project-a'},payload={'kind':'FindingRisk','featureId':'feature-a','findingId':'finding-a','assessmentRevision':'7'},stale=False,requestedBy='actor-a',createdAtMs='100',scopeDigest='b'*64,reviewedContent={'findingId':'finding-a','assessmentRevision':'7'},rationale='Exact reviewed finding and scope',resumeStatus='NotApplicable',operationPreview={'effect':'Local','targetIds':['finding-a'],'projectIds':['project-a'],'requestDigest':'c'*64})
case('dw14-approval-view','operation-result.r3',{'kind':'approvals.inspect','value':approval})
case('dw14-view-before3','operation-result',{'kind':'approvals.inspect','value':approval},False,False)
case('dw14-view-does-not-contaminate-feature-owner','operation-result.r3',{'kind':'features.request_plan_approval','value':approval},False,False)
notice=sample('NotificationRecord');notice.update(category='Completion',projectId='project-a',read=False,sourceId='completion-feature-a-7',links=[{'kind':'Feature','targetId':'feature-a','projectId':'project-a'}],requiresInput=False)
case('dw14-completion-notification','operation-result.r3',{'kind':'notifications.read','value':notice})
case('dw14-notification-metadata-before3','operation-result',{'kind':'notifications.read','value':notice},False,False)
frame=request('notifications.list','Query');frame['schemaRevision']=3;frame['body'].update(categories=['Completion'],read=False,completionOnly=True)
case('dw14-completion-stack-filter','domain-request.r3',frame)
mutate('dw14-filter-before3','dw14-completion-stack-filter',['schemaRevision'],1,entry='domain-request')
for state in [True,False]:
 frame=request('notifications.mark_read','Command');frame['body']['read']=state
 case('dw14-explicit-'+('read'if state else'unread'),'domain-request.r3',frame)
mutate('dw14-mark-read-is-command','input-notifications.mark_read-Command',['mode'],'Query')
mutate('dw14-detail-has-no-write-flag','input-notifications.read-Query',['body','read'],True)
mutate('dw14-ack-has-no-decision','input-notifications.acknowledge-Command',['body','decision'],'Approve')
for name in ['approvals.review_queue','notifications.mark_read']:
 mode=OPS[name]['mode'];frame=request(name,mode);frame['schemaRevision']=1
 case('dw14-no-legacy-'+name,'domain-request',frame,False,False)
for kind in ['Challenge','ProposedRule','Contradiction']:
 item=sample('KnowledgeReviewItem');item.update(kind=kind,priority='Highest',recurrence='3',sinceMs='100',informational=True,author='actor-a')
 if kind=='Contradiction':item.update(other=sample('KnowledgeClaim'),otherAuthor='actor-b')
 if kind=='Challenge':item.update(challenges=[sample('LessonChallenge')],moreChallenges='2')
 case('dw14-review-'+kind,'operation-result.r3',{'kind':'approvals.review_queue','value':{'items':[item],'hasMore':False}})
mutate('dw14-review-cannot-authorize','dw14-review-Challenge',['value','items',0,'informational'],False,False,True)
mutate('dw14-review-challenge-bound','dw14-review-Challenge',['value','items',0,'challenges'],[sample('LessonChallenge')for _ in range(4)],False,True)
mutate('dw14-review-continuation','dw14-review-Challenge',['value','hasMore'],True,False,True)
frame=request('approvals.review_queue','Query');frame['body']['page']['limit']=50
case('dw14-review-max-limit','domain-request.r3',frame)
mutate('dw14-review-limit-51','dw14-review-max-limit',['body','page','limit'],51,False,True)

# Source-owned review payloads retain their closed typed limits instead of one JSON metadata cap.
for kind,source in [('settings',{'kind':'Settings','entries':[sample('SettingAssignment')]}),('plan',{'kind':'FeaturePlan','plan':sample('PlanDraft')})]:
 inspected=sample('ApprovalViewRecord');inspected['reviewedSource']=source
 case('dw14-typed-review-'+kind,'operation-result.r3',{'kind':'approvals.inspect','value':inspected})
case('dw14-typed-review-before3','operation-result',{'kind':'approvals.inspect','value':inspected},False,False)
# DW21 retained usage reports, nullable attempt coverage, immutable tariffs and feature budgets.
for kind in TYPES['UsageReportKind']['values']:
 frame=request('router.usage','Query');frame['schemaRevision']=3;frame['body'].update(reportKind=kind,scope={'kind':'Workspace'},startMs='100',endMs='200',interval=' AUTO ',user=' actor-a ',provider='openai',model='model-a',tool='native/git.status',purpose='Compaction')
 case('dw21-view-'+kind,'domain-request.r3',frame)
mutate('dw21-filter-before3','dw21-view-Attempts',['schemaRevision'],1,entry='domain-request')
mutate('dw21-invalid-interval','dw21-view-Attempts',['body','interval'],'hour',False,True)
mutate('dw21-invalid-range','dw21-view-Attempts',['body','endMs'],'100',False,True)
frame=request('router.usage','Query');frame['schemaRevision']=3;frame['body'].update(interval='',user='')
case('dw21-empty-filter-normalization','domain-request.r3',frame)
for kind in ['AssistantUsage','AssistantActivity','McpUsage','CodeReviewUsage','RepositoryAnalysisUsage']:
 page=sample('UsageAggregatePage');page['context']['reportKind']=kind;page['items']=[{'kind':'Total','key':'requestCount','label':'Request Count','value':'2'},{'kind':'SeriesPoint','key':'requestCount','label':'Request Count','bucketStartMs':'100','value':'2'},{'kind':'Breakdown','dimension':'user','key':'actor-a','label':'actor-a','value':'2'}]
 case('dw21-report-'+kind,'operation-result.r3',{'kind':'router.usage','value':{'kind':'Report','report':page}})
filters=sample('UsageFilterOptions');filters.update(items=[{'dimension':'user','value':'actor-a'},{'dimension':'provider','value':'openai'}],nextCursor='bound-query-revision-cursor',hasMore=True)
case('dw21-filter-options','operation-result.r3',{'kind':'router.usage','value':{'kind':'Filters','filters':filters}})
mutate('dw21-report-page-continuation','dw21-filter-options',['value','filters','hasMore'],False,False,True)
attempt=sample('UsageAttemptRecord');attempt.update(id='ledger-a',requestId='request-a',attemptId='attempt-a',attemptNumber='1',sourceKind='HostAttempt',sourceId='attempt-a',actorId='actor-a',projectId='project-a',featureId='feature-a',workId='task-a',assignmentId='assignment-a',sessionId='session-a',purpose='Compaction',role='Coordinator',providerId='openai',connectionId='connection-a',modelId='catalog-a',resolvedModelId='upstream-a',state='Completed',outputTokens='10',reasoningTokens='5',unknownTail=False)
attempt['cost'].update(priceKind='Estimated',priceOrigin='OfficialSnapshot',amountMicroUsd='12',priceSnapshotId='snapshot-a',priceRevision='4',monetaryComplete=False,untrackedReason='Cache input units unavailable')
page=sample('UsageAttemptPage');page.update(items=[attempt]);page['totals'].update(attempts='1',trackedMicroUsd='12',estimatedMicroUsd='12',monetaryIncompleteAttempts='1')
case('dw21-partial-known-cost','operation-result.r3',{'kind':'router.usage','value':{'kind':'Attempts','page':page}})
# Missing input/cache metrics remain absent; a known subtotal is distinct from full monetary coverage.
mutate('dw21-nullable-counter-is-not-zero','dw21-partial-known-cost',['value','page','items',0,'inputTokens'],None,True,True)
legacy_attempt=copy.deepcopy(attempt);legacy_attempt.pop('attemptId');legacy_attempt.pop('attemptNumber');legacy_attempt.pop('actorId');legacy_attempt.pop('requestId',None);legacy_attempt['sourceKind']='LegacySessionUsage';legacy_attempt['sourceId']='legacy-source-session-a-batch-a-1'
for unknown in ['role','featureId','workId','assignmentId','providerId','connectionId','resolvedModelId']:legacy_attempt.pop(unknown,None)
legacy_attempt['cost'].pop('priceSnapshotId',None)
legacy_page=copy.deepcopy(page);legacy_page['items']=[legacy_attempt];legacy_page['coverage']={'state':'Partial','gaps':['legacy-request-identity-unavailable'],'moreGaps':False};legacy_page['totals'].update(attempts='0',trackedMicroUsd='0',estimatedMicroUsd='0',monetaryIncompleteAttempts='0',legacyUsageFacts='1',legacyObservationMicroUsd='12')
case('dw21-historical-missing-attribution','operation-result.r3',{'kind':'router.usage','value':{'kind':'Attempts','page':legacy_page}})
for kind in ['Unknown','Untracked','Free','Reported','Estimated']:
 observed=copy.deepcopy(attempt);cost=sample('UsageCostSnapshot');cost['priceKind']=kind
 if kind=='Free':cost.update(priceOrigin='LocalFree',amountMicroUsd='0',monetaryComplete=True);cost.pop('untrackedReason',None)
 elif kind=='Reported':cost.update(priceOrigin='ProviderReported',currency='EUR',originalAmount='1.2',untrackedReason='No configured currency conversion')
 elif kind=='Estimated':cost.update(priceOrigin='OfficialSnapshot',amountMicroUsd='80',monetaryComplete=True,subscriptionEquivalent=True);cost.pop('untrackedReason',None)
 observed['cost']=cost;observed['unknownTail']=kind=='Unknown';p=sample('UsageAttemptPage');p['items']=[observed];p['totals']['attempts']='1'
 if kind=='Estimated':p['totals'].update(trackedMicroUsd='80',estimatedMicroUsd='80')
 if kind in ['Unknown','Untracked','Reported']:p['totals']['monetaryIncompleteAttempts']='1'
 if kind=='Unknown':p['totals']['unknownTailAttempts']='1'
 if kind=='Free':p['totals']['localFreeAttempts']='1'
 case('dw21-cost-'+kind,'operation-result.r3',{'kind':'router.usage','value':{'kind':'Attempts','page':p}})
mutate('dw21-unknown-not-complete','dw21-cost-Unknown',['value','page','items',0,'cost','monetaryComplete'],True,False,True)
mutate('dw21-partial-needs-reason','dw21-cost-Unknown',['value','page','items',0,'cost','untrackedReason'],DELETE,False,True)
mutate('dw21-total-cannot-invent-cost','dw21-partial-known-cost',['value','page','totals','trackedMicroUsd'],'13',False,True)
for name in ['router.usage','router.price_status','router.price_override']:
 legacy=result(name,OPS[name]['result'])
 case('dw21-legacy-result-at3-'+name,'operation-result.r3',legacy,False,False)
current=copy.deepcopy(POS['dw21-partial-known-cost']);case('dw21-current-usage-at1','operation-result',current,False,False)
tariff=sample('PriceTariff');tariff.update(upstreamModelId='gpt-fixture',serviceTier='Standard',contextUpperInclusive='272000',modality='Text',chargeKind='CacheRead',unit='Token',units='1000000',amountUsd='0.1',endpointProfile='OpenAiResponses')
set_frame=request('router.price_override','Command');set_frame['schemaRevision']=3;set_frame['body'].pop('price');set_frame['body']['change']={'kind':'Set','tariffs':[tariff]}
case('dw21-set-tariff','domain-request.r3',set_frame)
clear=copy.deepcopy(set_frame);clear['body']['change']={'kind':'Clear'};case('dw21-clear-override','domain-request.r3',clear)
mutate('dw21-no-empty-override','dw21-clear-override',['body','change'],DELETE)
mutate('dw21-no-two-override-actions','dw21-clear-override',['body','price'],sample('PriceInput'))
mutate('dw21-clear-before3','dw21-clear-override',['schemaRevision'],1,entry='domain-request')
mutate('dw21-no-forged-override-origin','dw21-set-tariff',['body','change','origin'],'OfficialSnapshot')
mutate('dw21-invalid-context-tier','dw21-set-tariff',['body','change','tariffs',0,'contextLowerExclusive'],'272000',False,True)
mutate('dw21-character-unit','dw21-set-tariff',['body','change','tariffs',0,'unit'],'Character',True,True)
mutate('dw21-explicit-published-zero','dw21-set-tariff',['body','change','tariffs',0,'amountUsd'],'0',True,True)
view=sample('PriceCatalogView');view.update(catalogRevision='4',items=[{'providerId':'openai','modelId':'model-a','upstreamModelId':'gpt-fixture','origin':'OfficialSnapshot','snapshotId':'snapshot-a','tariff':tariff}],snapshots=[{'id':'snapshot-a','providerId':'openai','revision':'4','sourceUrl':'https://developers.openai.com/api/docs/pricing','sourceDigest':'a'*64,'parserVersion':'fixture-1','fetchedAtMs':'100','verifiedAtMs':'100'}],providers=[{'providerId':'openai','revision':'4','snapshotId':'snapshot-a','stale':True,'nextCheckAtMs':'200','error':'Refresh failed; last good source retained'}],models=[{'modelId':'model-unpriced','revision':'1','priceKind':'Untracked','untrackedReason':'No exact model/context/service mapping'}])
case('dw21-price-source-history','operation-result.r3',{'kind':'router.price_status','value':view})
case('dw21-clear-result','operation-result.r3',{'kind':'router.price_override','value':{'kind':'Cleared','modelId':'model-a','revision':'2'}})
for name in ['features.create','features.edit','projects.create','tasks.sync_plan']:
 frame=request(name,'Command');frame['schemaRevision']=3
 if name=='features.create':frame['body']['creation']['budget']={'kind':'Limit','microUsd':'1000000'}
 elif name=='features.edit':frame['body']['changes']={'budget':{'kind':'Off'}}
 else:
  plan=sample('AtomicWorkPlan');plan['features'][0]['budget']={'kind':'Limit','microUsd':'1000000'}
  frame['body']['initialPlan'if name=='projects.create'else'projectPlan']=plan
 case('dw21-budget-authoring-'+name,'domain-request.r3',frame)
for name in ['tasks.edit','issues.edit']:
 frame=request(name,'Command');frame['schemaRevision']=3;frame['body']['changes']['budget']={'kind':'Off'}
 case('dw21-no-card-cap-'+name,'domain-request.r3',frame,False,False)
work=sample('WorkRecord');work['kind']='Feature';work['budget']={'revision':'2','limitMicroUsd':'100','spentMicroUsd':'75','reservedMicroUsd':'10','warning':True,'continueRequired':True,'untrackedAttempts':'1','unknownTailAttempts':'1','accountingReady':False,'monetaryIncompleteAttempts':'1','legacyUsageFacts':'2'}
case('dw21-budget-coverage','operation-result.r3',{'kind':'features.get','value':work})
mutate('dw21-no-feature-budget-before3','dw21-budget-coverage',['kind'],'features.get',False,False,entry='operation-result.r2')
work['kind']='Issue';case('dw21-no-issue-budget','operation-result.r3',{'kind':'issues.get','value':work},False,True)

units=copy.deepcopy(POS['dw21-partial-known-cost']);units['value']['page']['items'][0]['unitQuantities']=[{'modality':'Text','chargeKind':'Input','unit':'Character','quantity':'500'}]
case('dw21-measured-units','operation-result.r3',units)
mutate('dw21-duplicate-measured-dimension','dw21-measured-units',['value','page','items',0,'unitQuantities'],units['value']['page']['items'][0]['unitQuantities']*2,False,True)
mutate('dw21-measured-quantity-bound','dw21-measured-units',['value','page','items',0,'unitQuantities'],[{'modality':'modality-'+str(i),'chargeKind':'Input','unit':'Character','quantity':'0'}for i in range(129)],False,True)
local=request('router.configure','Command');local['schemaRevision']=3;local['body']['action']['localFree']=True
case('dw21-explicit-local-billing','domain-request.r3',local)
mutate('dw21-explicit-billed-connection','dw21-explicit-local-billing',['body','action','localFree'],False,True,True)
mutate('dw21-local-billing-before3','dw21-explicit-local-billing',['schemaRevision'],2,entry='domain-request.r2')
mutate('dw21-local-policy-not-caller-authority','dw21-explicit-local-billing',['body','action','human'],True)
connection=sample('ConnectionRecord');connection['localFree']=False
case('dw21-inspect-stored-local-policy','operation-result.r3',{'kind':'router.connections','value':{'items':[connection],'hasMore':False}})
case('dw21-local-metadata-before3','operation-result.r2',{'kind':'router.connections','value':{'items':[connection],'hasMore':False}},False,False)
observed=copy.deepcopy(POS['dw21-cost-Free']);observed['value']['page']['items'][0]['connectionRevision']='7'
case('dw21-admitted-local-policy-revision','operation-result.r3',observed)
# Proposed plan-editor cap changes round-trip separately from effective feature configuration.
edit_plan=request('features.edit_plan','Command');edit_plan['schemaRevision']=3;edit_plan['body']['budget']={'kind':'Limit','microUsd':'1000000'}
case('dw21-plan-editor-budget','domain-request.r3',edit_plan)
withdraw=copy.deepcopy(edit_plan);withdraw['body'].pop('budget');withdraw['body']['clearBudgetProposal']=True
case('dw21-plan-editor-withdraw-budget','domain-request.r3',withdraw)
mutate('dw21-withdraw-before3','dw21-plan-editor-withdraw-budget',['schemaRevision'],2,entry='domain-request.r2')
mutate('dw21-withdraw-null','dw21-plan-editor-withdraw-budget',['body','clearBudgetProposal'],None,False,False)
mutate('dw21-withdraw-false','dw21-plan-editor-withdraw-budget',['body','clearBudgetProposal'],False,False,False)
mutate('dw21-withdraw-budget-xor','dw21-plan-editor-withdraw-budget',['body','budget'],{'kind':'Off'},False,True)

mutate('dw21-plan-editor-budget-before3','dw21-plan-editor-budget',['schemaRevision'],2,entry='domain-request.r2')
pending=sample('WorkRecord');pending['kind']='Feature';pending['pendingPlan']={'revision':'2','draft':sample('PlanDraft'),'budget':{'kind':'Off'}}
case('dw21-reopen-pending-budget','operation-result.r3',{'kind':'features.get','value':pending})
case('dw21-pending-budget-before3','operation-result.r2',{'kind':'features.get','value':pending},False,False)
digest_view=sample('WorkRecord');digest_view['kind']='Feature';digest_view['pendingPlan']={'revision':'2','draft':sample('PlanDraft'),'planDigest':'b'*64}
case('dw21-pending-approval-digest','operation-result.r3',{'kind':'features.get','value':digest_view})
case('dw21-pending-digest-before3','operation-result.r2',{'kind':'features.get','value':digest_view},False,False)
# Final retained-report representability: full labels, pre-epoch dates and truthful Clear history.
long_value='x'*65536
full_filters=request('router.usage','Query');full_filters['schemaRevision']=3;full_filters['body'].update(startMs='-315619200000',endMs='-283996800000',user=long_value,provider=long_value,model=long_value,tool=long_value)
case('dw21-full-filter-echo-input','domain-request.r3',full_filters)
negative_end=request('router.usage','Query');negative_end['schemaRevision']=3;negative_end['body']['endMs']='-1'
case('dw21-negative-end-default-start','domain-request.r3',negative_end)
invalid_range=copy.deepcopy(negative_end);invalid_range['body']['startMs']='0'
case('dw21-invalid-signed-range','domain-request.r3',invalid_range,False,True)
old_range=copy.deepcopy(negative_end);old_range['schemaRevision']=2
case('dw21-signed-range-before3','domain-request.r2',old_range,False,False)
long_page=sample('UsageAggregatePage');long_page['context']['appliedFilters'].update(user=long_value,provider=long_value,model=long_value,tool=long_value);long_page['items']=[{'kind':'SeriesPoint','key':'breakdown-user-stable-opaque-hash','label':long_value,'bucketStartMs':'-259200000','value':'1'},{'kind':'Breakdown','dimension':'user','key':long_value,'label':long_value,'value':'1'}]
case('dw21-long-labels-negative-week','operation-result.r3',{'kind':'router.usage','value':{'kind':'Report','report':long_page}})
options=sample('UsageFilterOptions');options['items']=[{'dimension':'user','value':long_value}]
case('dw21-long-filter-option','operation-result.r3',{'kind':'router.usage','value':{'kind':'Filters','filters':options}})
resolved=sample('UsageAttemptPage');resolved['context']['range']={'startMs':'-2592000001','endMs':'-1'}
case('dw21-negative-resolved-default-range','operation-result.r3',{'kind':'router.usage','value':{'kind':'Attempts','page':resolved}})
price_history=sample('PriceCatalogView');price_history['overrideHistory']=[{'kind':'Set','modelId':'model-a','revision':'2','tariffs':[sample('PriceTariff')],'updatedBy':'actor-a','updatedAtMs':'100'},{'kind':'Cleared','modelId':'model-a','revision':'3','updatedBy':'actor-b','updatedAtMs':'200'}]
case('dw21-clear-history-actor-time','operation-result.r3',{'kind':'router.price_status','value':price_history})
# Actual BalanceSummary can join128 unknown dimensions with three128-character names each.
reason_parts=[' '.join([(str(i)+'m').ljust(128,'m'),'c'*128,'u'*128])for i in range(128)]
full_reason='; '.join(reason_parts)
assert 4096<len(full_reason)<=65536
reason_report=copy.deepcopy(POS['dw21-partial-known-cost']);reason_report['value']['page']['items'][0]['cost']['untrackedReason']=full_reason
case('dw21-full-monetary-coverage-reason','operation-result.r3',reason_report)
# DW52 offline Help: text needs Help authority, while legacy projection retains real artifacts.
help_snapshot=sample('HelpSnapshot');help_snapshot.update(appVersion='0.1.0',helpRevision='2',registryRevision='3',generationOperation=sample('OperationRef'))
help_topic=sample('HelpTopicSummary');help_topic.update(id='help-workspace',version='0.1.0',title='Workspace',content=copy.deepcopy(ART),relatedCapabilities=['help.read','package/tool'],provenance={'kind':'Bundled','appVersion':'0.1.0','contentDigest':'a'*64},capabilities=[sample('HelpCapabilityMetadata')])
help_topic['capabilities'][0].update(operation='help.read',mode='Query',schemaRevision='3')
help_read={'kind':'Available','topic':help_topic,'passage':{'text':'λ'*65536,'offset':'0','nextCursor':'help-next','hasMore':True},'snapshot':help_snapshot}
case('dw52-inline-full-unicode-passage','operation-result.r3',{'kind':'help.read','value':help_read})
help_tail=copy.deepcopy(help_read);help_tail['passage']={'text':'Final passage','offset':'65536','hasMore':False};help_tail['snapshot'].update(canGenerate=False,cannotGenerateReason='host_maintenance_required')
case('dw52-help-only-final-passage','operation-result.r3',{'kind':'help.read','value':help_tail})
for availability in ['Missing','Stale','Unavailable']:
 view={'kind':'Unavailable','topicId':'help-workspace','requestedVersion':'old','availability':availability,'reason':'Exact local source is not available','snapshot':help_snapshot}
 if availability=='Stale':view['currentVersion']='0.1.0'
 case('dw52-explicit-'+availability.lower(),'operation-result.r3',{'kind':'help.read','value':view})
help_page={'items':[help_topic],'hasMore':False,'availability':'Available','snapshot':help_snapshot}
for op in ['help.search','help.topic_for_screen','help.package_guides']:
 page=copy.deepcopy(help_page)
 if op=='help.package_guides':
  page['items'][0].update(version='1.2.3',provenance={'kind':'Package','packageId':'package','packageVersion':'1.2.3','manifestDigest':'b'*64,'contentDigest':'c'*64})
 if op=='help.topic_for_screen':page['items'][0]['provenance']={'kind':'Generated','appVersion':'0.1.0','registryRevision':'3','contentDigest':'d'*64}
 case('dw52-current-'+op,'operation-result.r3',{'kind':op,'value':page})
frame=request('help.read','Query');frame['schemaRevision']=3;frame['body'].update(cursor='help-next',maxChars='65536')
case('dw52-read-passage-cursor','domain-request.r3',frame)
frame=request('help.topic_for_screen','Query');frame['schemaRevision']=3;frame['body'].pop('capabilityRevision');frame['body'].update(current=True,page={'limit':20})
case('dw52-current-screen-bootstrap','domain-request.r3',frame)
mutate('dw52-screen-both-selectors','dw52-current-screen-bootstrap',['body','capabilityRevision'],'1',False,False)
mutate('dw52-screen-current-false','dw52-current-screen-bootstrap',['body','current'],False,False,False)
mutate('dw52-null-revision-alongside-current','dw52-current-screen-bootstrap',['body','capabilityRevision'],None,False,False)
mutate('dw52-screen-current-before3','dw52-current-screen-bootstrap',['schemaRevision'],1,False,False,entry='domain-request')
mutate('dw52-passage-limit-bound','dw52-read-passage-cursor',['body','maxChars'],'65537',False,True)
mutate('dw52-passage-limit-zero','dw52-read-passage-cursor',['body','maxChars'],'0',False,False)
mutate('dw52-read-cursor-before3','dw52-read-passage-cursor',['schemaRevision'],1,False,False,entry='domain-request')
mutate('dw52-passage-cursor-mismatch','dw52-inline-full-unicode-passage',['value','passage','hasMore'],False,False,True)
mutate('dw52-generation-reason-missing','dw52-help-only-final-passage',['value','snapshot','cannotGenerateReason'],None,False,True)
mutate('dw52-current-view-before3','dw52-inline-full-unicode-passage',['value','passage','offset'],'0',False,False,entry='operation-result')
case('dw52-legacy-read-not-current','operation-result.r3',result('help.read','HelpReadResult'),False,False)

# All graph revision-3 bindings, selected results and strict source/identity boundaries.
from graph_fixtures import append_graph_cases
append_graph_cases(case,sample,BASE)
# Schema revision 3 of skills.resources (revision-2 documents are frozen): each resource carries
# its skill-relative path and executable flag beside its artifact; revision 1 keeps plain refs.
case('r3-input-skills.resources','domain-request.r3',domain('skills.resources',3))
skill_resources={'items':[{'path':'references/setup.md','artifact':copy.deepcopy(ART),'executable':False},{'path':'scripts/run.sh','artifact':{**ART,'artifactId':'artifact-b'},'executable':True}],'hasMore':True,'nextCursor':'cursor-a'}
case('r3-result-skills.resources','operation-result.r3',{'kind':'skills.resources','value':skill_resources})
case('r3-result-skills.resources-empty','operation-result.r3',{'kind':'skills.resources','value':{'items':[],'hasMore':False}})
case('r1-result-skills.resources-refs','operation-result',{'kind':'skills.resources','value':{'items':[copy.deepcopy(ART)],'hasMore':False}})
case('reject-r1-result-skills.resources-paths','operation-result',{'kind':'skills.resources','value':skill_resources},False,False)
case('reject-r2-result-skills.resources-paths','operation-result.r2',{'kind':'skills.resources','value':skill_resources},False,False)
case('reject-r3-result-skills.resources-plain-refs','operation-result.r3',{'kind':'skills.resources','value':{'items':[copy.deepcopy(ART)],'hasMore':False}},False,False)
for i,bad in enumerate(['/etc/passwd','../escape.md','C:\\x.md','a//b.md','']):  # dev-host: allow-path rejection fixtures: paths the contract must refuse
 case(f'reject-r3-result-skills.resources-path-{i}','operation-result.r3',{'kind':'skills.resources','value':{'items':[{**skill_resources['items'][0],'path':bad}],'hasMore':False}},False,False)
case('reject-r3-result-skills.resources-no-executable','operation-result.r3',{'kind':'skills.resources','value':{'items':[{k:v for k,v in skill_resources['items'][0].items() if k!='executable'}],'hasMore':False}},False,False)
# Every newly registered domain revision has an admitted input and matching result fixture.
for name,revisions in REVISIONS.items():
 if 3 not in revisions or name not in OPS:continue
 definition=OPS[name]
 for mode in ([definition['mode']]if definition['mode']!='Hybrid'else['Query','Command']):
  # Keep the pre-Usage generic forms alongside newer budget-specific coverage.
  if name in ['features.edit','features.create','features.edit_plan','tasks.sync_plan','projects.create'] or not any(c['typedValid']and c['entry']=='domain-request.r3'and (v:=json.loads(c['raw'])).get('schemaRevision')==3 and v.get('mode')==mode and v.get('body',{}).get('kind')==name for c in CASES):
   frame=request(name,mode);frame['schemaRevision']=3;case('dw13-r3-admission-'+name+'-'+mode,'domain-request.r3',frame)
 if name=='features.get' or not any(c['typedValid']and c['entry']=='operation-result.r3'and json.loads(c['raw']).get('kind')==name for c in CASES):
  output=result(name,definition['result'])
  if TYPES.get(definition['result'],{}).get('kind')=='versioned':
   output['value']=selection3 if definition['result']=='AllocationSelection' else sample(TYPES[definition['result']]['current'])
  case('dw13-r3-binding-'+name,'operation-result.r3',output)

# DW33: exact source-scope revisions are distinct from listing/search pagination witnesses.
for name in ['conventions.list','conventions.search','conventions.resources','conventions.version']:
 source=next(json.loads(c['raw']) for c in CASES if c['typedValid'] and c['entry']=='domain-request.r3' and json.loads(c['raw']).get('body',{}).get('kind')==name)
 source['schemaRevision']=4
 case('dw33-r4-admission-'+name,'domain-request.r3',source)
 output=next(copy.deepcopy(json.loads(c['raw'])) for c in CASES if c['typedValid'] and c['entry']=='operation-result.r3' and json.loads(c['raw']).get('kind')==name)
 if name in ['conventions.list','conventions.search','conventions.version']:output['value']['sourceScopeRevision']='2'
 case('dw33-r4-source-revision-'+name,'operation-result.r4',output)
 if name in ['conventions.list','conventions.search']:
  bad=copy.deepcopy(output);bad['value']['sourceScopeRevision']=None
  case('dw33-reject-null-source-revision-'+name,'operation-result.r4',bad,False,False)
  bad=copy.deepcopy(output);bad['value']['sourceScopeRevision']='0'
  case('dw33-reject-zero-source-revision-'+name,'operation-result.r4',bad,False,False)
  case('dw33-reject-source-revision-before4-'+name,'operation-result.r3',output,False,False)

# DW89's additive history direction has its own recorded revision-3 admission.
for scope in [{'rootId':'root-a'},{'projectId':'project-a'}]:
 newest={'protocol':'1.0-draft.1','queryId':'newest-events','schemaRevision':3,'query':{'kind':'history.events','limit':200,'newestFirst':True,**scope}}
 case('dw89-r3-newest-'+('root'if 'rootId'in scope else'project'),'query-request.r3',newest)
forward=copy.deepcopy(newest);forward['query']['newestFirst']=False
case('dw89-r3-forward-project','query-request.r3',forward)
for revision in [1,2]:
 old=copy.deepcopy(newest);old['schemaRevision']=revision
 case('dw89-direction-before-r3-'+str(revision),'query-request'+('.r2'if revision==2 else''),old,False,False)
for invalid in [None,'true']:
 bad=copy.deepcopy(newest);bad['query']['newestFirst']=invalid
 case('dw89-invalid-direction-'+('null'if invalid is None else'string'),'query-request.r3',bad,False,False)
# DW36: source metadata revision5, all native engine declarations and strict field gates.
from metadata_fixtures import append_metadata_cases
append_metadata_cases(case,sample,request,ART)

# DW140: history.events registers revision3; qualify its continuation and empty-tail
# output shapes alongside the already recorded newest-first request fixtures.
for suffix in ['more','empty-tail']:
 case('dw140-r3-history-events-'+suffix,'operation-result.r3',copy.deepcopy(POS['r2-result-history.events-'+suffix]))

from purge_fixtures import append_purge_cases
append_purge_cases(case,sample,request)

# DW150: every desktop operation negotiates revision 3 because its result reaches
# DesktopRecord; inspect exposes the tree and input accepts a native target.
desktop_ops=['desktop.inspect','desktop.capture','desktop.request_control','desktop.input','desktop.release_control']
tree={'revision':'a'*64,'platform':'macos-ax','nodes':[{'targetId':'mac:42:0','parentId':None,'role':'AXButton','name':'Apply','description':None,'enabled':True,'actions':['AXPress']}],'truncated':False}
for name in desktop_ops:
 definition=OPS[name]
 mode=definition['mode']
 frame=request(name,mode);frame['schemaRevision']=3
 case('dw150-r3-input-'+name,'domain-request.r3',frame)
 output=result(name,definition['result'])
 record=output['value']['desktop'] if name=='desktop.capture' else output['value']
 record['accessibility']=copy.deepcopy(tree)
 case('dw150-r3-result-'+name,'operation-result.r3',output)
 if name=='desktop.inspect':
  case('dw150-reject-r1-tree','operation-result',output,False,False)
  case('dw150-reject-r2-tree','operation-result.r2',output,False,False)
target=request('desktop.input','Command');target['schemaRevision']=3
target['body']['action']={'kind':'Target','targetId':'mac:42:0','snapshotRevision':'a'*64,'action':{'kind':'Invoke','action':'AXPress'}}
case('dw150-r3-target-input','domain-request.r3',target)
old=copy.deepcopy(target);old.pop('schemaRevision')
case('dw150-reject-r1-target-input','domain-request',old,False,False)
old['schemaRevision']=2
case('dw150-reject-r2-target-input','domain-request.r2',old,False,False)

# Schema revision 8 (outgoing MCP): server-targeted inputs name the server's scope, and a server
# record carries its last failure and, for a human, its saved transport (credential handles only).
mcp_ops=[('mcp.servers','Query'),('mcp.configure','Command'),('mcp.connect','Command'),('mcp.discover','Command'),
 ('mcp.select_tools','Command'),('mcp.resources','Query'),('mcp.prompts','Query'),('mcp.capabilities','Query')]
def mcp_request(name,mode,revision=8):
 obj=request(name,mode)
 if revision is not None:obj['schemaRevision']=revision
 obj['body']['scope']={'kind':'Workspace'};return obj
for name,mode in mcp_ops:
 case('r8-input-'+name,'domain-request.r8',mcp_request(name,mode))
case('r1-input-mcp.connect-workspace','domain-request',{**request('mcp.connect','Command')})
case('reject-r1-input-mcp.connect-scope','domain-request',mcp_request('mcp.connect','Command',None),False,False)
mcp_http={'kind':'Http','endpoint':'https://fixture.invalid/mcp','credentialRef':'mcp-fixture-handle'}
mcp_stdio={'kind':'Stdio','process':sample('ProcessSpec')}
mcp_server_r8={**sample('McpServer'),'lastFailure':'Connection refused','configuration':mcp_http}
case('r8-result-mcp.servers','operation-result.r8',{'kind':'mcp.servers','value':{'items':[mcp_server_r8,{**sample('McpServer'),'configuration':mcp_stdio}],'hasMore':False}})
for name in ['mcp.configure','mcp.connect']:
 case('r8-result-'+name,'operation-result.r8',{'kind':name,'value':mcp_server_r8})
case('r8-result-mcp.select_tools-plain','operation-result.r8',{'kind':'mcp.select_tools','value':sample('McpServer')})
for name,t in [('mcp.discover','Page<McpCapability>'),('mcp.capabilities','Page<McpCapability>'),('mcp.resources','Page<McpResource>'),('mcp.prompts','Page<McpPrompt>')]:
 case('r8-result-'+name,'operation-result.r8',{'kind':name,'value':sample(t)})
case('reject-r1-result-mcp-server-configuration','operation-result',{'kind':'mcp.configure','value':mcp_server_r8},False,False)
case('reject-r8-result-mcp-server-secret-value','operation-result.r8',{'kind':'mcp.connect','value':{**mcp_server_r8,'configuration':{**mcp_http,'token':'synthetic-not-a-token'}}},False,False)

# Schema revision 8 (repository settings): settings.* inputs may name one repository of the
# addressed project (`repositoryId`, with a Project scope), and an entry from a repository's own
# layer names it (`sourceRepositoryId`). Earlier revisions never see either member.
def repository_settings(name,mode,revision=8):
 obj=request(name,mode)
 obj['body']['scope']={'kind':'Project','projectId':'project-a'}
 obj['body']['repositoryId']='repo-a'
 if revision is not None:obj['schemaRevision']=revision
 return obj
for name,mode in [('settings.read_effective','Query'),('settings.validate','Query'),('settings.save_revision','Command'),('settings.explain_source','Query')]:
 case('r8-input-'+name+'-repository','domain-request.r8',repository_settings(name,mode))
 case('reject-r1-input-'+name+'-repository','domain-request',repository_settings(name,mode,None),False,False)
 case('r8-input-'+name,'domain-request.r8',{**request(name,mode),'schemaRevision':8})
repository_entry={**sample('SettingEntry'),'sourceScope':{'kind':'Project','projectId':'project-a'},'sourceRepositoryId':'repo-a'}
for name in ['settings.read_effective','settings.save_revision','settings.explain_source']:
 case('r8-result-'+name+'-repository','operation-result.r8',{'kind':name,'value':{'items':[repository_entry],'hasMore':False}})
 case('reject-r1-result-'+name+'-repository','operation-result',{'kind':name,'value':{'items':[repository_entry],'hasMore':False}},False,False)
# Schema revision 8 (skill history): a draft states why (`rationale`), and the revision records the
# draft returns carry who made them, in which session, their state and their approval outcome.
# Earlier revisions never see any of these members.
def draft_rationale(name,revision=8):
 obj=request(name,'Command')
 obj['body']['rationale']='Fix the checklist order'
 if revision is not None:obj['schemaRevision']=revision
 return obj
for name in ['skills.draft','roles.draft']:
 case('r8-input-'+name+'-rationale','domain-request.r8',draft_rationale(name))
 case('reject-r1-input-'+name+'-rationale','domain-request',draft_rationale(name,None),False,False)
 case('r8-input-'+name,'domain-request.r8',{**request(name,'Command'),'schemaRevision':8})
for name in ['router.catalog','router.connections','router.route','router.pin','router.availability','router.price_status','router.configure']:
 case('r45-input-'+name,'domain-request.r45',{**request(name,OPS[name]['mode']),'schemaRevision':45})
embedded_model={**model_r2,'id':'a'*64,'upstreamModelId':'a'*64,'endpointProfile':'EmbeddedLocal','connectionId':'embedded-local','offeredEfforts':['Low','High']}
case('r45-result-embedded-model','operation-result.r45',{'kind':'router.catalog','value':{'items':[embedded_model],'hasMore':False}})
case('reject-r4-result-embedded-model','operation-result.r4',{'kind':'router.catalog','value':{'items':[embedded_model],'hasMore':False}},False,False)
inline_skill = draft_rationale('skills.draft', 44)
legacy_skill_content = inline_skill['body'].pop('content')
inline_skill['body']['contentText'] = '# Deploy\nReview the checklist first.'
case('r44-input-skills.draft-inline','domain-request.r44',inline_skill)
case('r44-input-skills.draft-artifact','domain-request.r44',draft_rationale('skills.draft',44))
case('reject-r8-input-skills.draft-inline','domain-request.r8',{**inline_skill,'schemaRevision':8},False,False)
case('reject-r44-input-skills.draft-both-sources','domain-request.r44',
     {**inline_skill,'body':{**inline_skill['body'],'content':legacy_skill_content}},False,False)
no_skill_content = copy.deepcopy(inline_skill)
no_skill_content['body'].pop('contentText')
case('reject-r44-input-skills.draft-no-source','domain-request.r44',no_skill_content,False,False)
for name in ['dreaming.instructions','skills.discover','skills.read','skills.history','skills.rollback','roles.read','roles.history','roles.rollback']:
 for mode in (['Query','Command'] if OPS[name]['mode']=='Hybrid' else [OPS[name]['mode']]):
  case('r8-input-'+name+('-'+mode.lower() if OPS[name]['mode']=='Hybrid' else ''),'domain-request.r8',{**request(name,mode),'schemaRevision':8})
instruction_history={**sample('InstructionRecord'),'author':'agent-a','sessionId':'session-a','rationale':'Fix the checklist order','state':'Proposed','approvalOutcome':'Pending'}
for name in ['skills.history','roles.history']:
 case('r8-result-'+name+'-provenance','operation-result.r8',{'kind':name,'value':{'items':[instruction_history],'hasMore':False}})
 case('reject-r1-result-'+name+'-provenance','operation-result',{'kind':name,'value':{'items':[instruction_history],'hasMore':False}},False,False)
# Schema revision 8 (skills and lessons): a draft names the lessons it came from (`lessonIds`), a
# revision's record lists them, and a lesson lists the skill revisions that name it (`skills`).
# Earlier revisions never see any of these members.
def draft_lessons(name,revision=8):
 obj=request(name,'Command')
 obj['body']['lessonIds']=['claim-a','claim-b']
 if revision is not None:obj['schemaRevision']=revision
 return obj
for name in ['skills.draft','roles.draft']:
 case('r8-input-'+name+'-lessons','domain-request.r8',draft_lessons(name))
 case('reject-r1-input-'+name+'-lessons','domain-request',draft_lessons(name,None),False,False)
 case('reject-r8-input-'+name+'-lesson-id','domain-request.r8',{**draft_lessons(name),'body':{**draft_lessons(name)['body'],'lessonIds':['']}},False,False)
for name in ['approvals.review_queue','knowledge.search','knowledge.read','knowledge.subgraph','knowledge.entity_bundle','knowledge.entity_graph','knowledge.claim_bundle','knowledge.expand_frontier','knowledge.query','knowledge.tagged_lessons']:
 for mode in (['Query','Command'] if OPS[name]['mode']=='Hybrid' else [OPS[name]['mode']]):
  case('r8-input-'+name+('-'+mode.lower() if OPS[name]['mode']=='Hybrid' else ''),'domain-request.r8',{**request(name,mode),'schemaRevision':8})
instruction_lessons={**sample('InstructionRecord'),'lessonIds':['claim-a','claim-b']}
for name in ['skills.history','roles.history']:
 case('r8-result-'+name+'-lessons','operation-result.r8',{'kind':name,'value':{'items':[instruction_lessons],'hasMore':False}})
 case('reject-r1-result-'+name+'-lessons','operation-result',{'kind':name,'value':{'items':[instruction_lessons],'hasMore':False}},False,False)
claim_skills={**claim_r2,'lesson':{**lesson_record,'skills':[{'instructionId':'skill-a','name':'deploy','revision':'2'}]}}
for name in ['knowledge.search','knowledge.tagged_lessons']:
 case('r8-result-'+name+'-skills','operation-result.r8',{'kind':name,'value':{'items':[claim_skills],'hasMore':False}})
 case('reject-r2-result-'+name+'-skills','operation-result.r2',{'kind':name,'value':{'items':[claim_skills],'hasMore':False}},False,False)
# Exact source identity and publication mode are revision-35 documentation inputs.
docs=request('repository_docs.generate','Command')
docs['schemaRevision']=35
docs['body']['analysisRunId']='analysis-run-a'
for delivery in ['Stage','Commit','CommitAndPush']:
 frame=copy.deepcopy(docs);frame['body']['delivery']=delivery
 case('repository-docs-'+delivery,'domain-request.r35',frame)
early=copy.deepcopy(frame);early.pop('schemaRevision')
case('repository-docs-r35-fields-before-r35','domain-request',early,False,False)

# Revision 30 (DW-249): a search page reports its retrieval mode and whether a candidate cap limited it.
case('r30-input-knowledge.search','domain-request.r30',{**request('knowledge.search','Query'),'schemaRevision':30})
search_r30={'kind':'knowledge.search','value':{'items':[claim_skills],'hasMore':False,'mode':'Hybrid','workLimited':True}}
case('r30-result-knowledge.search-mode','operation-result.r30',search_r30)
case('r30-result-knowledge.search-lexical-empty','operation-result.r30',{'kind':'knowledge.search','value':{'items':[],'hasMore':False,'mode':'LexicalOnly','workLimited':False}})
case('reject-r29-result-knowledge.search-mode','operation-result.r29',search_r30,False,False)
case('reject-r30-result-knowledge.search-without-mode','operation-result.r30',{'kind':'knowledge.search','value':{'items':[claim_skills],'hasMore':False}},False,False)
# Revision 31 (DW-250): a caller may bound a search page by approximate tokens; the page reports its tokens and the budget that applied.
case('r31-input-knowledge.search-budget','domain-request.r31',domain('knowledge.search',31,budgetTokens=8000))
case('r31-input-knowledge.search-plain','domain-request.r31',domain('knowledge.search',31))
case('reject-r30-input-knowledge.search-budget','domain-request.r30',domain('knowledge.search',30,budgetTokens=8000),False,False)
case('reject-r31-input-knowledge.search-zero-budget','domain-request.r31',domain('knowledge.search',31,budgetTokens=0),False,False)
case('reject-r31-input-knowledge.search-budget-above-bound','domain-request.r31',domain('knowledge.search',31,budgetTokens=1000001),False,False)
search_r31={'kind':'knowledge.search','value':{'items':[claim_skills],'nextCursor':'v1.6865.abc','hasMore':True,'mode':'Hybrid','workLimited':False,'approximateTokens':'42','budgetTokens':8000}}
case('r31-result-knowledge.search-budget','operation-result.r31',search_r31)
case('r31-result-knowledge.search-unbounded','operation-result.r31',{'kind':'knowledge.search','value':{'items':[],'hasMore':False,'mode':'LexicalOnly','workLimited':False,'approximateTokens':'0'}})
case('r31-result-knowledge.search-r30-shape','operation-result.r31',search_r30)
case('reject-r30-result-knowledge.search-tokens','operation-result.r30',search_r31,False,False)
# DW-456 adds repository-scoped review history without changing older requests.
case('r32-input-reviews.list-repository','domain-request.r32',domain('reviews.list',32,repositoryId='repo-a'))
case('reject-r15-input-reviews.list-repository','domain-request.r15',domain('reviews.list',15,repositoryId='repo-a'),False,False)
case('reject-r1-input-reviews.list-repository','domain-request',domain('reviews.list',1,repositoryId='repo-a'),False,False)
# Revisions 25 and 28 change document results and retain the existing request envelopes.
for revision in (25,28):
 for name,mode in [('documents.import','Command'),('documents.list','Query')]:
  case(f'r{revision}-input-{name}',f'domain-request.r{revision}',{**request(name,mode),'schemaRevision':revision})
 case(f'r{revision}-input-documents.read','artifact-query-request',{**recorded('artifact-query-Read'),'schemaRevision':revision})
 for variant,name in [('Share','share'),('Move','move'),('DisableRetrieval','disable_retrieval'),('RemoveIndex','remove_index')]:
  case(f'r{revision}-input-documents.{name}','artifact-command-request',{**recorded('artifact-'+variant),'schemaRevision':revision})
reextract=request('documents.index','Command')
reextract['schemaRevision']=27
reextract['body']['reextract']=True
case('r27-input-documents.index','domain-request.r27',reextract)
for name in ('run','runs','report','settings','instructions','propose','revert','review'):
 operation='dreaming.'+name
 modes=['Query','Command'] if OPS[operation]['mode']=='Hybrid' else [OPS[operation]['mode']]
 for mode in modes:
  frame={**request(operation,mode),'schemaRevision':24}
  if name=='run':frame['body']['cancelRunId']='run-a'
  if name=='settings' and mode=='Command':
   frame['body']['config'].update(modelId='model-a',effort='High',minimumIntervalMs='3600000',
    maxTurns='12',maxTokens='128000',maxElapsedMs='1200000',maxMicroUsd='1000')
  if name=='instructions' and mode=='Query':frame['body']['page']={'limit':20}
  if name=='propose':
   frame['body'].update(change={'kind':'Retract'},rationale='conflicting evidence',prevalence='scope only',
    evidence=[sample('DreamEvidenceReference')])
  if name=='revert':
   del frame['body']['proposalId']
   frame['body']['allChanges']=True
  case(f'r24-input-dreaming.{name}-{mode}','domain-request.r24',frame)
 payload=result(operation,OPS[operation]['result'])
 if name in ('run','report'):payload['value']['detail']=sample('DreamRunDetail')
 if name=='runs':
  payload['value']['items']=[{**sample('DreamRun'),'detail':sample('DreamRunDetail')}]
 if name=='settings':payload['value']['config']['modelId']='model-a'
 if name=='revert':payload['value']=sample('DreamRevertOutcome')
 case(f'r24-result-dreaming.{name}','operation-result.r24',payload)
mutate('reject-dream-run-resume-and-cancel','r24-input-dreaming.run-Command',['body','resumeRunId'],'run-b',schema=True)
mutate('reject-dream-revert-both-targets','r24-input-dreaming.revert-Command',['body','proposalId'],'proposal-a')
mutate('reject-dream-settings-too-many-turns','r24-input-dreaming.settings-Command',['body','config','maxTurns'],'101',schema=True)
mutate('reject-dream-proposal-without-evidence','r24-input-dreaming.propose-Command',['body','evidence'],DELETE,schema=True)
# Schema revision 3 (GitHub sync, DW-40): verified issue links, account diagnostics and resumable poll status.
for name in ['issues.publish','issues.link']:
 case('r3-input-'+name,'domain-request.r3',{**request(name,'Command'),'schemaRevision':3})
 github_issue_link={**sample('GithubIssueLink'),'url':'https://github.com/Acme/kit/issues/42'}
 case('r3-result-'+name,'operation-result.r3',{'kind':name,'value':github_issue_link})
 case('reject-r1-result-'+name+'-issue-link','operation-result',{'kind':name,'value':github_issue_link},False,False)
case('r3-input-github.account-query','domain-request.r3',{**request('github.account','Query'),'schemaRevision':3})
case('r3-input-github.account-command','domain-request.r3',{**request('github.account','Command'),'schemaRevision':3})
github_account_r3={**sample('GithubAccountState'),'apiHost':'github.com','authorizationState':'Connected','permissionRevision':'2','grantedScopes':['repo'],'failure':'Token expired'}
case('r3-result-github.account','operation-result.r3',{'kind':'github.account','value':github_account_r3})
case('reject-r1-result-github.account-diagnostics','operation-result',{'kind':'github.account','value':github_account_r3},False,False)
case('r3-input-github.poll_status','domain-request.r3',{**request('github.poll_status','Query'),'schemaRevision':3})
poll_page={**request('github.poll_status','Query'),'schemaRevision':3};poll_page['body']['page']={'limit':50,'cursor':'cursor-a'}
case('r3-input-github.poll_status-page','domain-request.r3',poll_page)
poll_page_r1=request('github.poll_status','Query');poll_page_r1['body']['page']={'limit':50}
case('reject-r1-input-github.poll_status-page','domain-request',poll_page_r1,False,False)
github_poll_view={**sample('GithubPollStatusView'),'endpoints':[sample('GithubPollEndpoint')],'intake':{'items':[{**sample('GithubIssueIntakeView'),'url':'https://github.com/Acme/kit/issues/42'}],'hasMore':False}}
case('r3-result-github.poll_status','operation-result.r3',{'kind':'github.poll_status','value':github_poll_view})
case('reject-r1-result-github.poll_status-view','operation-result',{'kind':'github.poll_status','value':github_poll_view},False,False)
# DW-458: scoped conversation metadata, with all older session result shapes retained.
def session_case(case_id):
 return json.loads(next(c['raw'] for c in CASES if c['id']==case_id))

session33=request('sessions.get','Query')
case('r33-input-sessions.get','domain-request.r33',{**session33,'schemaRevision':33})
session_value=session_case('r2-result-sessions.get')['value']
project_session33={**session_value,'projectId':'project-a','acceptsInput':True}
output={'kind':'sessions.get','value':project_session33}
case('r33-result-sessions.get-project','operation-result.r33',output)
case('r33-result-sessions.get-workspace','operation-result.r33',
 {'kind':'sessions.get','value':{**session_value,'acceptsInput':True}})
case('r33-result-sessions.get-retired','operation-result.r33',
 {'kind':'sessions.get','value':{**project_session33,'rootId':'root-a','acceptsInput':False}})
case('reject-r1-session-scope','operation-result',output,False,False)
case('reject-r2-session-scope','operation-result.r2',output,False,False)
for name, mode in [('sessions.list','Query'),('sessions.start','Command'),('sessions.end','Command')]:
 case(f'r33-input-{name}','domain-request.r33',{**request(name,mode),'schemaRevision':33})
 result33={'items':[project_session33],'hasMore':False} if name=='sessions.list' else project_session33
 case(f'r33-result-{name}','operation-result.r33',{'kind':name,'value':result33})
managed_append=session_case('r3-input-sessions.append_message')
managed_append.pop('replyRoute')
case('r33-input-sessions.append_message','session-command-request.r3',
 {**managed_append,'schemaRevision':33})
case('r33-input-sessions.append_screen_context','domain-request.r33',
 {**session_case('input-sessions.append_screen_context-Command'),'schemaRevision':33})
for name in ['sessions.append_message','sessions.append_screen_context']:
 case(f'r33-result-{name}','operation-result.r33',{'kind':name,'value':project_session33})
# The owner may request a structured Home reply. The exact schema is bound with the message.
structured_append={**session_case('r3-input-sessions.append_message'),
 'schemaRevision':46,'replyOutputSchema':{
  'schemaId':'devworks.chat/reply','revision':'1',
  'sha256':'5cdad67bc2f0f36fb1f12ccfb1a8d1c1cfb9481eb35df179e69d62ab94e778bf'}}
case('r46-input-sessions.append_message','session-command-request.r46',structured_append)
thinking_append={**structured_append,
 'replyRoute':{'intent':{'kind':'Model','modelId':'embedded-snapshot'},'effort':'High'},
 'replyThinkingOffModel':'embedded-snapshot'}
thinking_append.pop('replyOutputSchema')
case('r46-input-sessions.append_message-thinking-off','session-command-request.r46',thinking_append)
case('reject-r33-thinking-off','session-command-request.r3',
 {**thinking_append,'schemaRevision':33},False,False)
case('reject-r33-structured-reply','session-command-request.r3',
 {**structured_append,'schemaRevision':33},False,False)
case('r46-result-sessions.append_message','operation-result.r41',
 {'kind':'sessions.append_message','value':session_r2})
# Retain the raw request and result examples recorded at the source of each older installer.
# The enclosed revision stays unchanged even when the canonical DTO shape has since moved.
archive = json.loads(Path(__file__).with_name('installer-wire-fixtures.json').read_text())
for sha, fixtures in archive.items():
 for fixture in fixtures:
  operation = fixture['operation']
  wire, shape = fixture['negotiatedRevision'], fixture['shapeRevision']
  assert ALIASES[operation][wire] == shape
  base = fixture['entry']
  if base in ('domain-request','operation-result'):
   entry = alias_entry(base,wire,shape)
  else:
   entry = next((f'{base}.r{k}' for k in range(wire,1,-1)
                 if (D/f'{base}.r{k}.schema.json').exists()),base)
  identifier = f'installer-{sha[:9]}-r{wire}-{fixture["fixtureId"]}'
  case(identifier,entry,json.loads(fixture['raw']))

# These aliases had request fixtures but no result examples at the exact revision in the
# archived candidate. Exercise each accepted shape, including the versioned document values.
for name, revisions in ALIASES.items():
 for wire, shape in revisions.items():
  entry = alias_entry('operation-result',wire,shape)
  if any(c['entry']==entry and json.loads(c['raw']).get('kind')==name for c in CASES):
   continue
  result_type = OPS[name]['result'] if name in OPS else LEGACY_RESULTS[name]
  definition = TYPES.get(result_type,{})
  if definition.get('kind')=='versioned' and shape>=definition['revision']:
   result_type = definition['current']
  case(f'compat-r{wire}-result-{name}',entry,result(name,result_type))

# The installer alias still refuses members that first appeared at its later shape.
early_settings = request('imports.settings','Query')
early_settings.pop('schemaRevision')
early_settings['body']['proposal'] = import_config
case('reject-signed-r1-import-settings-delta','domain-request.compat1to1',early_settings,False,False)
early_doc = {**reextract,'schemaRevision':10}
case('reject-document-reextract-r10','domain-request.compat10to25',early_doc,False,False)
# DW-80 keeps package provenance and exact owned subjects in revision 34.
package_suite = {
 **sample('EvalSuiteRecord'), 'origin':'Package', 'name':'fixture/tool-quality',
 'packageOrigin':{'packageId':'fixture','version':'1.2.3','manifestDigest':'a'*64,
                  'contributionId':'fixture/tool-quality','directory':'evals/tool-quality'},
 'measures':[{'kind':'PackageContribution','name':'fixture/echo'}],
}
package_suite_result = {'kind':'evals.suite','value':package_suite}
case('dw80-r34-package-suite','operation-result.compat34to38',package_suite_result)
case('dw80-package-suite-refused-at-r23','operation-result.compat23to37',package_suite_result,False,False)
bad_package_suite = copy.deepcopy(package_suite_result)
bad_package_suite['value']['packageOrigin']['manifestDigest']='invalid'
case('dw80-invalid-package-suite-digest','operation-result.compat34to38',bad_package_suite,False,False)
for operation in ('evals.suites','evals.suite','evals.suite_history','evals.draft_suite',
                  'evals.propose_suite','evals.activate_suite','evals.accept_exception'):
 case('dw80-r34-input-'+operation,'domain-request.compat34to38',
      {**request(operation,OPS[operation]['mode']),'schemaRevision':34})
# Keep both the original F13 wire bindings and their canonical replacements in the fixture set.
for name, aliases in ALIASES.items():
 if not name.startswith('evals.'):
  continue
 for wire, shape in aliases.items():
  frame=request(name,OPS[name]['mode'])
  for revision,entry in ((wire,alias_entry('domain-request',wire,shape)),(shape,f'domain-request.r{shape}')):
   if not any(c['typedValid'] and c['entry']==entry and json.loads(c['raw']).get('body',{}).get('kind')==name for c in CASES):
    case(f'eval-r{revision}-input-{name}',entry,{**frame,'schemaRevision':revision})
update_review=request('workspace.approve_install','Command')
update_review['schemaRevision']=40
update_review['body']['evaluationReason']='Override eval digest\nReviewed signed binary against observed baseline.'
case('signed-update-exact-eval-review','domain-request.r40',update_review)
# DW-556: the removal preview and the command that confirms its digest.
removal_digest=sample('Digest')
removal_preview={
 'discoveredModelCount':'11','protectedModelCount':'0','bindingDigest':removal_digest,
}
removal_result={
 'kind':'router.connections',
 'value':{'items':[{**sample('ConnectionRecord'),'id':'conn-a','removalPreview':removal_preview}],'hasMore':False},
}
confirmed_removal={
 'kind':'RemoveConnectionWithDiscoveredModels','connectionId':'conn-a',
 'expectedRevision':'1','bindingDigest':removal_digest,
}
case('r4-input-router.connections','domain-request.r4',domain('router.connections',4))
case('r4-result-connections-removal-preview','operation-result.r4',removal_result)
case('reject-r3-result-connections-removal-preview','operation-result.r3',removal_result,False,False)
case('r5-input-configure-confirmed-removal','domain-request.r5',command_at('router.configure',5,action=confirmed_removal))
case('reject-r4-configure-confirmed-removal','domain-request.r4',command_at('router.configure',4,action=confirmed_removal),False,False)
# Project Chat selects an existing checkout. Auto delegates to an assignment-owned checkout.
antigravity={'kind':'Antigravity','model':'gemini-4-neon','thinking':'low'}
case('r42-input-sessions.start-antigravity','domain-request.r42',command_at('sessions.start',42,
 scope={'kind':'Project','projectId':'project-a'},title='Review the project worktree',
 hostedAgent={**antigravity,'worktree':'worktree-a','worktreeRevision':'7'}))
case('r42-input-agents.delegate-antigravity','domain-request.r42',command_at('agents.delegate',42,
 rootId='root-a',expectedControlRevision='1',taskIds=['task-a'],roleId='worker',
 instruction="Verify the assigned task's acceptance criteria.",hostedAgent=antigravity))
claude={'kind':'ClaudeCode','model':'haiku'}
scoped_claude={**claude,'worktree':'worktree-a','worktreeRevision':'7'}
claude_chat={'scope':{'kind':'Project','projectId':'project-a'},'title':'Review the project worktree'}
case('r42-input-sessions.start-legacy-claude','domain-request.r42',
 command_at('sessions.start',42,**claude_chat,hostedAgent=claude))
case('reject-r42-input-sessions.start-scoped-claude','domain-request.r42',
 command_at('sessions.start',42,**claude_chat,hostedAgent=scoped_claude),False,False)
case('r43-input-sessions.start-scoped-claude','domain-request.r43',
 command_at('sessions.start',43,**claude_chat,hostedAgent=scoped_claude))
for revision in (42, 43):
 case(f'r{revision}-input-agents.delegate-claude',f'domain-request.r{revision}',
  command_at('agents.delegate',revision,rootId='root-a',expectedControlRevision='1',
   taskIds=['task-a'],roleId='worker',
   instruction="Verify the assigned task's acceptance criteria.",hostedAgent=claude))
(D/'domain-fixtures.json').write_text(json.dumps(CASES,indent=2)+'\n')
print(json.dumps({'fixtures':len(CASES),'positive':sum(c['typedValid'] for c in CASES),'negative':sum(not c['typedValid'] for c in CASES),'inputOperationModes':sum(2 if d['mode']=='Hybrid' else 1 for d in OPS.values()),'resultOperations':len(OPS)+len(LEGACY_RESULTS)}))
