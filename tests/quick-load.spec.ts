import {test,expect,Page} from '@playwright/test';
import {readFileSync} from 'node:fs';

const fixture=JSON.parse(readFileSync('tests/fixtures/ui.json','utf8'));
const SAVE_A='/saves/career-a/save.fm';
const SAVE_B='/saves/career-b/save.fm';
const MODIFIED_MS=Date.UTC(2026,11,20,18,30,45);

async function setup(page:Page,options?:{saves?:string[];storage?:string|null;throwStorage?:boolean}){
 const saves=options?.saves??[SAVE_A,SAVE_B];
 await page.route('**/__scout_fixture',route=>route.fulfill({json:fixture}));
 await page.addInitScript(({saves,storage,throwStorage})=>{
  (window as any).__calls=[];
  if(throwStorage){
   const origGet=Storage.prototype.getItem;
   const origSet=Storage.prototype.setItem;
   Storage.prototype.getItem=function(key:string){
    if(key==='foxy-quick-load-v1')throw new Error('Storage disabled');
    return origGet.call(this,key);
   };
   Storage.prototype.setItem=function(key:string,value:string){
    if(key==='foxy-quick-load-v1')throw new Error('Storage disabled');
    return origSet.call(this,key,value);
   };
  }else if(storage!==undefined&&!window.sessionStorage.getItem('__ql_seeded')){
   window.sessionStorage.setItem('__ql_seeded','1');
   if(storage===null)window.localStorage.removeItem('foxy-quick-load-v1');
   else window.localStorage.setItem('foxy-quick-load-v1',storage);
  }
  (window as any).__TAURI_INTERNALS__={invoke:async(command:string,args:any)=>{
   (window as any).__calls.push({command,args});
   if(command==='recent_saves')return saves;
   if(command==='choose_save')return saves[0]||null;
   if(command==='list_saves')return saves;
   if(command==='load_save')return fetch('/__scout_fixture').then(r=>r.json());
   if(command==='quick_load'){
    const snapshot=await fetch('/__scout_fixture').then(r=>r.json());
    return {path:args.paths.at(-1),modified_ms:Date.UTC(2026,11,20,18,30,45),snapshot};
   }
   if(command==='load_preferences')return null;
   if(command==='role_report')return {current:[],potential:[]};
   if(command==='quit_app')return;
   throw new Error('Unexpected command '+command);
  }};
 },{saves,storage:options?.storage,throwStorage:options?.throwStorage});
 await page.goto('/');
}

test('empty state shows guidance, keeps manual controls, and handles corrupt or unavailable storage',async({page})=>{
 const errors:string[]=[];
 page.on('pageerror',e=>errors.push(e.message));
 await setup(page,{storage:null});
 const quickButton=page.getByRole('button',{name:'Quick Load',exact:true});
 const toggle=page.getByRole('button',{name:'Linked (0)',exact:true});
 await expect(quickButton).toBeDisabled();
 await expect(toggle).toHaveAttribute('aria-expanded','false');
 await expect(page.getByText(/No saves linked yet/i)).toBeVisible();
 await expect(page.getByRole('button',{name:'Load save',exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:'Load save',exact:true})).toBeEnabled();
 await page.screenshot({path:'test-results/quick-empty.png',fullPage:true});

 // Corrupt payloads never crash or trigger automatic pinning.
 for(const bad of ['{not-json','{}','[1,2]',JSON.stringify([SAVE_A,42])]){
  await page.evaluate(value=>window.localStorage.setItem('foxy-quick-load-v1',value),bad);
  await page.reload();
  await expect(page.getByRole('button',{name:'Linked (0)',exact:true})).toBeVisible();
  await expect(page.getByRole('button',{name:'Quick Load',exact:true})).toBeDisabled();
 }
 expect(await page.evaluate(()=>(window as any).__calls.filter((c:any)=>c.command==='quick_load').length)).toBe(0);

 // Unavailable localStorage degrades cleanly to in-memory pins.
 const page2=await page.context().newPage();
 const errors2:string[]=[];
 page2.on('pageerror',e=>errors2.push(e.message));
 await setup(page2,{throwStorage:true});
 await page2.getByRole('button',{name:'Linked (0)',exact:true}).click();
 await page2.getByRole('button',{name:'Link current save',exact:true}).click();
 await expect(page2.getByRole('button',{name:'Linked (1)',exact:true})).toBeVisible();
 await expect(page2.getByRole('button',{name:'Quick Load',exact:true})).toBeEnabled();
 await expect(page2.getByText(/session only/i)).toBeVisible();
 expect(errors2).toEqual([]);
 await page2.close();
 expect(errors).toEqual([]);
});

test('pin two paths, persist across reload, narrow layout, and invoke exact paths on quick load',async({page})=>{
 const errors:string[]=[];
 page.on('pageerror',e=>errors.push(e.message));
 await setup(page,{storage:null});
 const toggle=page.getByRole('button',{name:'Linked (0)',exact:true});
 await toggle.click();
 await expect(toggle).toHaveAttribute('aria-expanded','true');
 await expect(page.getByText(/same career/i)).toBeVisible();
 await expect(page.getByText(/unsaved/i)).toBeVisible();

 // Pin first path and confirm dedup prevents duplicates.
 const pathInput=page.getByLabel('Full path to .fm file',{exact:true});
 await pathInput.fill(SAVE_A);
 const addButton=page.getByRole('button',{name:'Link current save',exact:true});
 await addButton.click();
 await expect(page.getByRole('button',{name:'Linked (1)',exact:true})).toBeVisible();
 await expect(addButton).toBeDisabled();
 await expect(page.getByText(/already linked/i)).toBeVisible();

 // Pin second path with identical filename in a different folder.
 await pathInput.fill(SAVE_B);
 await expect(addButton).toBeEnabled();
 await addButton.click();
 await expect(page.getByRole('button',{name:'Linked (2)',exact:true})).toBeVisible();

 // Reload and verify persistence.
 await page.reload();
 expect(await page.evaluate(()=>JSON.parse(window.localStorage.getItem('foxy-quick-load-v1')||'[]'))).toEqual([SAVE_A,SAVE_B]);
 expect(await page.evaluate(()=>(window as any).__calls.filter((c:any)=>c.command==='quick_load').length)).toBe(0);

 // Expanded narrow viewport shows distinguishable paths and removal controls without overflow.
 await page.setViewportSize({width:390,height:844});
 await page.getByRole('button',{name:'Linked (2)',exact:true}).click();
 await expect(page.getByRole('button',{name:`Remove ${SAVE_A}`,exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:`Remove ${SAVE_B}`,exact:true})).toBeVisible();
 await expect(page.locator('.quick-load-list')).toContainText('career-a');
 await expect(page.locator('.quick-load-list')).toContainText('career-b');
 expect(await page.locator('body').evaluate(el=>el.scrollWidth)).toBeLessThanOrEqual(390);
 await page.screenshot({path:'test-results/quick-pins.png',fullPage:true});

 // Desktop quick load invokes exact pinned paths and displays filename, timestamp, game date, and results.
 await page.setViewportSize({width:1440,height:1000});
 await page.getByRole('button',{name:'Quick Load',exact:true}).click();
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
 const quickCalls=await page.evaluate(()=>(window as any).__calls.filter((c:any)=>c.command==='quick_load'));
 expect(quickCalls).toEqual([{command:'quick_load',args:{paths:[SAVE_A,SAVE_B]}}]);

 const expectedDate=new Date(fixture.game_date+'T12:00:00').toLocaleDateString('en-GB',{day:'2-digit',month:'short',year:'numeric'});
 const expectedTime=new Date(MODIFIED_MS).toLocaleString('en-GB',{day:'2-digit',month:'short',year:'numeric',hour:'2-digit',minute:'2-digit',second:'2-digit'});
 const fileMeta=page.locator('.file-name');
 await expect(fileMeta).toContainText('save.fm');
 await expect(fileMeta).toContainText(expectedTime);
 await expect(fileMeta).toContainText(expectedDate);
 await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(6);
 await expect(pathInput).toHaveValue(SAVE_B);
 await page.screenshot({path:'test-results/quick-loaded.png',fullPage:true});
 expect(errors).toEqual([]);
});

test('quick load failure retains previous data and filename; manual load recovers and clears quick timestamp',async({page})=>{
 await setup(page,{storage:JSON.stringify([SAVE_A,SAVE_B])});
 await page.getByRole('button',{name:'Quick Load',exact:true}).click();
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
 await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(6);
 const expectedTime=new Date(MODIFIED_MS).toLocaleString('en-GB',{day:'2-digit',month:'short',year:'numeric',hour:'2-digit',minute:'2-digit',second:'2-digit'});
 await expect(page.locator('.file-name')).toContainText(expectedTime);

 // Trigger quick load failure.
 await page.evaluate(()=>{
  const orig=(window as any).__TAURI_INTERNALS__.invoke;
  (window as any).__TAURI_INTERNALS__.invoke=async(command:string,args:any)=>{
   if(command==='quick_load')throw new Error('The newest pinned save is still being written.');
   return orig(command,args);
  };
 });
 await page.getByRole('button',{name:'Quick Load',exact:true}).click();
 await expect(page.getByRole('alert')).toContainText('still being written');
 await expect(page.locator('.file-name')).toContainText('save.fm');
 await expect(page.locator('.file-name')).toContainText(expectedTime);
 await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(6);
 await page.screenshot({path:'test-results/quick-error.png',fullPage:true});

 // Manual recovery updates path and clears quick timestamp.
 await page.locator('aside details').first().locator('summary').first().click();
 await page.getByLabel('Full path to .fm file',{exact:true}).fill('/saves/manual/recovered.fm');
 await page.getByRole('button',{name:'Load save',exact:true}).click();
 await expect(page.locator('.file-name')).toContainText('recovered.fm');
 await expect(page.locator('.file-name')).not.toContainText(expectedTime);
 await expect(page.getByRole('alert')).toHaveCount(0);
});

test('removal, clear, keyboard escape, and busy state prevent concurrent loads',async({page})=>{
 await setup(page,{storage:JSON.stringify([SAVE_A,SAVE_B])});
 const toggle=page.getByRole('button',{name:'Linked (2)',exact:true});
 await toggle.click();
 await page.getByRole('button',{name:`Remove ${SAVE_A}`,exact:true}).click();
 await expect(page.getByRole('button',{name:'Linked (1)',exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:`Remove ${SAVE_B}`,exact:true})).toBeFocused();
 expect(await page.evaluate(()=>JSON.parse(window.localStorage.getItem('foxy-quick-load-v1')||'[]'))).toEqual([SAVE_B]);

 // Escape closes panel and restores focus to toggle.
 await page.keyboard.press('Escape');
 await expect(page.getByRole('button',{name:'Linked (1)',exact:true})).toHaveAttribute('aria-expanded','false');
 await expect(page.getByRole('button',{name:'Linked (1)',exact:true})).toBeFocused();

 // Clear removes all pins and disables Quick Load.
 await page.getByRole('button',{name:'Linked (1)',exact:true}).click();
 await page.getByRole('button',{name:'Clear linked saves',exact:true}).click();
 await expect(page.getByRole('button',{name:'Linked (0)',exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:'Quick Load',exact:true})).toBeDisabled();
 expect(await page.evaluate(()=>JSON.parse(window.localStorage.getItem('foxy-quick-load-v1')||'[]'))).toEqual([]);

 // Re-pin and verify busy disables both quick and manual load concurrently.
 await page.getByLabel('Full path to .fm file',{exact:true}).fill(SAVE_A);
 await page.getByRole('button',{name:'Link current save',exact:true}).click();
 await page.evaluate(()=>{
  (window as any).__quickAttempts=0;
  (window as any).__TAURI_INTERNALS__.invoke=async(command:string,args:any)=>{
   if(command==='quick_load'){
    (window as any).__quickAttempts++;
    return new Promise(resolve=>{(window as any).__resolveQuick=()=>fetch('/__scout_fixture').then(r=>r.json()).then(snapshot=>resolve({path:args.paths[0],modified_ms:Date.UTC(2026,11,20,18,30,45),snapshot}));});
   }
   return null;
  };
 });
 await page.getByRole('button',{name:'Quick Load',exact:true}).click();
 await expect(page.getByRole('button',{name:'Quick loading…',exact:true})).toBeDisabled();
 await expect(page.getByRole('button',{name:'Loading…',exact:true})).toBeDisabled();
 expect(await page.evaluate(()=>(window as any).__quickAttempts)).toBe(1);
 await page.evaluate(()=>(window as any).__resolveQuick());
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:'Quick Load',exact:true})).toBeEnabled();
});
