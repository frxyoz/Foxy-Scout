import {test,expect,Page} from '@playwright/test';
import {readFileSync} from 'node:fs';

const fixture=JSON.parse(readFileSync('tests/fixtures/ui.json','utf8'));
async function setup(page:Page,data=fixture,legacyNight?:boolean){
 await page.route('**/__scout_fixture',route=>route.fulfill({json:data}));
 await page.addInitScript(({legacyNight})=>{
  if(legacyNight!==undefined&&!localStorage.getItem('preferences-test-seeded')){
   localStorage.setItem('foxy-night',JSON.stringify(legacyNight));
   localStorage.setItem('preferences-test-seeded','true');
  }
  (window as any).__exports=[];
  (window as any).__TAURI_INTERNALS__={invoke:async(command:string,args?:any)=>{
   if(command==='recent_saves'||command==='list_saves')return ['/fixtures/example.fm'];
   if(command==='choose_save')return '/fixtures/example.fm';
   if(command==='load_save')return fetch('/__scout_fixture').then(r=>r.json());
   if(command==='load_preferences')return null;
   if(command==='role_report')return {current:[],potential:[]};
   if(command==='export_csv'){(window as any).__exports.push(args);return '/fixtures/export.csv';}
   if(command==='quit_app')return;
   throw new Error('Unexpected command '+command);
  }};
 },{legacyNight});
 await page.goto('/');
 await page.getByRole('button',{name:'Load save',exact:true}).click();
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
}
const settings=(page:Page)=>page.getByRole('region',{name:'Settings',exact:true});
async function openSettings(page:Page){
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await expect(page.getByRole('heading',{name:'Preferences',exact:true})).toBeVisible();
}

test('appearance follows the system, ignores old accent choices and preserves focus',async({page})=>{
 await page.emulateMedia({colorScheme:'light'});
 await page.addInitScript(() => localStorage.setItem('foxy-accent', JSON.stringify('blue')));
 await setup(page);
 await openSettings(page);
 await expect(page.getByLabel('Appearance',{exact:true})).toHaveValue('system');
 await page.emulateMedia({colorScheme:'dark'});
 await expect(page.locator('html')).toHaveAttribute('data-theme','night');
 await page.emulateMedia({colorScheme:'light'});
 await expect(page.locator('html')).toHaveAttribute('data-theme','light');
 await expect(settings(page).getByRole('group',{name:'Accent color',exact:true})).toHaveCount(0);
 await expect(page.locator('html')).not.toHaveAttribute('data-accent');
 expect(await page.locator('html').evaluate(el => getComputedStyle(el).getPropertyValue('--accent').trim())).toBe('#a64017');
 await settings(page).screenshot({path:'test-results/preferences-fixed-palette-light.png'});
 await page.getByLabel('Appearance',{exact:true}).selectOption('dark');
 await page.getByRole('button',{name:'Close settings',exact:true}).click();
 await expect(page.getByRole('button',{name:'Settings',exact:true})).toBeFocused();
 await page.reload();
 await openSettings(page);
 await expect(page.getByLabel('Appearance',{exact:true})).toHaveValue('dark');
 await expect(settings(page).getByRole('group',{name:'Accent color',exact:true})).toHaveCount(0);
 expect(await page.locator('html').evaluate(el => getComputedStyle(el).getPropertyValue('--accent').trim())).toBe('#ff944d');
 await settings(page).screenshot({path:'test-results/preferences-fixed-palette-dark.png'});
 await page.keyboard.press('Escape');
 await expect(settings(page)).toHaveCount(0);
 await expect(page.getByRole('button',{name:'Settings',exact:true})).toBeFocused();
});

test('compact rows stay aligned while scrolling a virtual table and visual preferences persist',async({page})=>{
 const data=structuredClone(fixture);
 data.players=Array.from({length:200},(_,i)=>({...fixture.players[0],UID:1000+i,Name:`Player ${String(i).padStart(3,'0')}`}));
 await setup(page,data);
 await openSettings(page);
 await page.getByLabel('Table density',{exact:true}).selectOption('compact');
 await page.getByLabel('Show rating bars',{exact:true}).uncheck();
 await page.getByLabel('Motion',{exact:true}).selectOption('reduced');
 await page.keyboard.press('Escape');
 await expect(page.locator('html')).toHaveAttribute('data-density','compact');
 await expect(page.locator('html')).toHaveAttribute('data-motion','reduced');
 await expect(page.locator('.score-fill').first()).toBeHidden();
 await expect(page.locator('.results tbody tr[aria-label]').first().locator('td').first()).toHaveCSS('height','28px');
 expect(await page.locator('.results tbody tr[aria-label]').count()).toBeLessThan(70);
 await page.locator('.table-scroll').evaluate(el=>{el.scrollTop=el.scrollHeight;});
 await expect(page.getByRole('row',{name:'Open Player 199',exact:true})).toBeVisible();
 await page.reload();
 await openSettings(page);
 await expect(page.getByLabel('Table density',{exact:true})).toHaveValue('compact');
 await expect(page.getByLabel('Show rating bars',{exact:true})).not.toBeChecked();
 await expect(page.getByLabel('Motion',{exact:true})).toHaveValue('reduced');
});

test('exchange-rate drafts allow blank input and reset restores all defaults',async({page})=>{
 await setup(page);
 await openSettings(page);
 const rate=page.getByLabel('USD per €1',{exact:true});
 await rate.fill('');
 await expect(rate).toHaveValue('');
 await rate.fill('1.25');
 await rate.blur();
 await expect(rate).toHaveValue('1.25');
 await rate.fill('0');
 await rate.blur();
 await expect(rate).toHaveValue('1.25');
 await page.getByLabel('Currency',{exact:true}).selectOption('USD');
 await page.getByLabel('Appearance',{exact:true}).selectOption('dark');
 await page.getByLabel('Table density',{exact:true}).selectOption('compact');
 await page.getByLabel('Show rating bars',{exact:true}).uncheck();
 await page.getByLabel('Motion',{exact:true}).selectOption('reduced');
 await settings(page).getByRole('button',{name:'Reset preferences',exact:true}).click();
 await expect(page.getByLabel('Appearance',{exact:true})).toHaveValue('system');
 await expect(page.getByLabel('Table density',{exact:true})).toHaveValue('comfortable');
 await expect(page.getByLabel('Show rating bars',{exact:true})).toBeChecked();
 await expect(page.getByLabel('Motion',{exact:true})).toHaveValue('system');
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('EUR');
 await expect(rate).toHaveValue('1.1127');
 await page.reload();
 await openSettings(page);
 await expect(page.getByLabel('Appearance',{exact:true})).toHaveValue('system');
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('EUR');
 await expect(page.getByLabel('USD per €1',{exact:true})).toHaveValue('1.1127');
});

for(const legacyNight of [true,false])test(`legacy night preference ${legacyNight} migrates to explicit appearance`,async({page})=>{
 await setup(page,fixture,legacyNight);
 await openSettings(page);
 await expect(page.getByLabel('Appearance',{exact:true})).toHaveValue(legacyNight?'dark':'light');
});

test('GBP manual rate editing, independent persistence, switching and reset',async({page})=>{
 await setup(page);
 await openSettings(page);
 await page.getByLabel('USD per €1',{exact:true}).fill('1.35');
 await page.getByLabel('USD per €1',{exact:true}).blur();
 await page.getByLabel('Currency',{exact:true}).selectOption('GBP');
 const gbpRate=page.getByLabel('USD per £1',{exact:true});
 await expect(gbpRate).toHaveValue('1.25');
 await expect(settings(page)).toContainText(/manual/i);
 await gbpRate.fill('');
 await expect(gbpRate).toHaveValue('');
 await gbpRate.blur();
 await expect(gbpRate).toHaveValue('1.25');
 await gbpRate.fill('0');
 await gbpRate.press('Enter');
 await expect(gbpRate).toHaveValue('1.25');
 await gbpRate.fill('1.4');
 await gbpRate.press('Enter');
 await expect(gbpRate).toHaveValue('1.4');
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('GBP');
 const selectOverflow=await page.getByLabel('Currency',{exact:true}).evaluate(el=>el.scrollWidth>el.clientWidth);
 expect(selectOverflow).toBe(false);
 await settings(page).screenshot({path:'test-results/gbp-settings.png'});
 await page.getByLabel('Currency',{exact:true}).selectOption('EUR');
 await expect(page.getByLabel('USD per €1',{exact:true})).toHaveValue('1.35');
 // Same numeric rate on both currencies must still clear stale draft when switching.
 await page.getByLabel('USD per €1',{exact:true}).fill('1.4');
 await page.getByLabel('USD per €1',{exact:true}).blur();
 await page.getByLabel('USD per €1',{exact:true}).fill('99');
 await page.getByLabel('Currency',{exact:true}).selectOption('GBP');
 await expect(page.getByLabel('USD per £1',{exact:true})).toHaveValue('1.4');
 await page.reload();
 await openSettings(page);
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('GBP');
 await expect(page.getByLabel('USD per £1',{exact:true})).toHaveValue('1.4');
 await settings(page).getByRole('button',{name:'Reset preferences',exact:true}).click();
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('EUR');
 await expect(page.getByLabel('USD per €1',{exact:true})).toHaveValue('1.1127');
 await page.getByLabel('Currency',{exact:true}).selectOption('GBP');
 await expect(page.getByLabel('USD per £1',{exact:true})).toHaveValue('1.25');
 expect(await page.evaluate(()=>({eur:localStorage.getItem('foxy-rate'),gbp:localStorage.getItem('foxy-rate-gbp')})))
  .toEqual({eur:'1.1127',gbp:'1.25'});
});

test('GBP filters players and staff strictly, exports converted sorted CSV, and restores saved searches',async({page})=>{
 const data=structuredClone(fixture);
 data.players=[
  {...fixture.players[0],UID:501,Name:'Exact Twenty',CA:160,MarketValue:25_000_000,ReleaseClauses:'Minimum fee: $25,000,000'},
  {...fixture.players[0],UID:502,Name:'Just Below',CA:150,MarketValue:24_999_999.5,ReleaseClauses:''},
  {...fixture.players[0],UID:503,Name:'Just Above',CA:170,MarketValue:25_000_000.5,ReleaseClauses:''},
  {...fixture.players[0],UID:504,Name:'Zero Value',CA:140,MarketValue:0,ReleaseClauses:''},
  {...fixture.players[0],UID:505,Name:'Missing Value',CA:180,MarketValue:null,ReleaseClauses:''},
 ];
 data.staff=[
  {...fixture.staff[0],uid:601,name:'High Wage Coach',ca:160,Wage:1_250_000,WeeklyWage:25_000,attributes:{...fixture.staff[0].attributes,Possession:15}},
  {...fixture.staff[0],uid:602,name:'Mid Wage Coach',ca:170,Wage:625_000,WeeklyWage:12_500,attributes:{...fixture.staff[0].attributes,Possession:15}},
  {...fixture.staff[0],uid:603,name:'Missing Wage Coach',ca:180,Wage:null,WeeklyWage:null,attributes:{...fixture.staff[0].attributes,Possession:15}},
 ];
 await setup(page,data);
 await openSettings(page);
 await page.getByLabel('USD per €1',{exact:true}).fill('1.15');
 await page.getByLabel('USD per €1',{exact:true}).blur();
 await page.getByLabel('Currency',{exact:true}).selectOption('GBP');
 await expect(page.getByLabel('USD per £1',{exact:true})).toHaveValue('1.25');
 await page.keyboard.press('Escape');

 // Player GBP column filter: £20M ceiling excludes sub-unit above and null, includes exact/below/zero.
 await page.getByRole('button',{name:'+ Add condition',exact:true}).click();
 await page.getByLabel('Condition 1 column',{exact:true}).selectOption('MarketValue');
 await page.getByLabel('Condition 1 operator',{exact:true}).selectOption('lte');
 await page.getByLabel('Condition 1 value',{exact:true}).fill('20000000');
 await page.getByRole('button',{name:'Apply filters',exact:true}).click();
 await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(3);
 await expect(page.getByRole('row',{name:'Open Exact Twenty',exact:true})).toContainText('£20,000,000');
 await expect(page.getByRole('row',{name:'Open Just Above',exact:true})).toHaveCount(0);
 await expect(page.getByRole('row',{name:'Open Missing Value',exact:true})).toHaveCount(0);
 await page.getByRole('button',{name:'Market Value',exact:true}).click();
 await expect(page.locator('.results tbody tr[aria-label]').first()).toHaveAttribute('aria-label','Open Exact Twenty');
 await page.screenshot({path:'test-results/gbp-players.png',fullPage:true});

 await page.getByRole('button',{name:'Export CSV',exact:true}).click();
 await expect(page.getByRole('dialog')).toContainText('GBP');
 await page.getByRole('button',{name:'Save CSV',exact:true}).click();
 const playerCsv=await page.evaluate(()=>(window as any).__exports.at(-1).contents as string);
 expect(playerCsv.indexOf('Exact Twenty')).toBeLessThan(playerCsv.indexOf('Just Below'));
 expect(playerCsv.indexOf('Just Below')).toBeLessThan(playerCsv.indexOf('Zero Value'));
 expect(playerCsv).toContain('£20,000,000');
 expect(playerCsv).not.toContain('Just Above');
 expect(playerCsv).not.toContain('Missing Value');

 // Save GBP search with custom rate 1.4, then switch away and restore.
 await openSettings(page);
 await page.getByLabel('USD per £1',{exact:true}).fill('1.4');
 await page.getByLabel('USD per £1',{exact:true}).blur();
 await page.keyboard.press('Escape');
 await page.getByLabel('Search name',{exact:true}).fill('GBP £20M cap');
 await page.getByRole('button',{name:'Save search',exact:true}).click();

 await openSettings(page);
 await page.getByLabel('USD per £1',{exact:true}).fill('1.25');
 await page.getByLabel('USD per £1',{exact:true}).blur();
 await page.getByLabel('Currency',{exact:true}).selectOption('EUR');
 await page.keyboard.press('Escape');
 await page.getByLabel('Saved searches',{exact:true}).selectOption({label:'GBP £20M cap'});
 await openSettings(page);
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('GBP');
 await expect(page.getByLabel('USD per £1',{exact:true})).toHaveValue('1.4');
 await page.getByLabel('Currency',{exact:true}).selectOption('EUR');
 await expect(page.getByLabel('USD per €1',{exact:true})).toHaveValue('1.15');
 // Reset GBP rate to 1.25 for staff filter assertion.
 await page.getByLabel('Currency',{exact:true}).selectOption('GBP');
 await page.getByLabel('USD per £1',{exact:true}).fill('1.25');
 await page.getByLabel('USD per £1',{exact:true}).blur();
 await page.keyboard.press('Escape');

 // Staff GBP money filter & converted table/CSV export.
 await page.getByRole('button',{name:'Staff',exact:true}).click();
 await page.getByRole('button',{name:'+ Add condition',exact:true}).click();
 await page.getByLabel('Condition 1 column',{exact:true}).selectOption('WeeklyWage');
 await page.getByLabel('Condition 1 operator',{exact:true}).selectOption('gte');
 await page.getByLabel('Condition 1 value',{exact:true}).fill('15000');
 await page.getByRole('button',{name:'Apply staff filters',exact:true}).click();
 await expect(page.locator('.results tbody tr[aria-label]')).toHaveCount(1);
 await expect(page.getByRole('row',{name:'Open High Wage Coach',exact:true})).toContainText('£20,000');
 await expect(page.getByRole('columnheader',{name:/Weekly wage/})).toBeInViewport();
 await page.screenshot({path:'test-results/gbp-staff.png',fullPage:true});

 await page.getByRole('button',{name:'Export CSV',exact:true}).click();
 await expect(page.getByRole('dialog')).toContainText('GBP');
 await page.getByRole('button',{name:'Save CSV',exact:true}).click();
 const staffCsv=await page.evaluate(()=>(window as any).__exports.at(-1).contents as string);
 expect(staffCsv).toContain('High Wage Coach');
 expect(staffCsv).toContain('"20000"');
 expect(staffCsv).not.toContain('Mid Wage Coach');
 expect(staffCsv).not.toContain('Missing Wage Coach');

 // Legacy EUR saved search restores EUR rate without modifying GBP rate.
 await page.evaluate(()=>{
  const legacy={id:'legacy-eur',name:'Legacy EUR',configuration:{
   mode:'Staff',group:'Overview',currency:'EUR',rate:1.18,sort:null,
   filters:{search:'',age:[18,80],nations:[],roles:[],preferredRoles:[],attr:'Attacking',min:1,sort:'CA',columnRules:[]}
  }};
  const current=JSON.parse(localStorage.getItem('foxy-saved-searches-v1')||'[]');
  localStorage.setItem('foxy-saved-searches-v1',JSON.stringify([...current,legacy]));
 });
 await page.reload();
 await page.getByRole('button',{name:'Staff',exact:true}).click();
 await page.getByLabel('Saved searches',{exact:true}).selectOption({label:'Legacy EUR'});
 await openSettings(page);
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('EUR');
 await expect(page.getByLabel('USD per €1',{exact:true})).toHaveValue('1.18');
 await page.getByLabel('Currency',{exact:true}).selectOption('GBP');
 await expect(page.getByLabel('USD per £1',{exact:true})).toHaveValue('1.25');
});
